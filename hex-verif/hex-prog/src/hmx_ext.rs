//! The `hmx_all` block family: every HMX assembly form the toolchain accepts,
//! gated by ISA version, over the same VTCM layout as the `hmx` family.
//!
//! Each block sets up the USR FP mode, optionally clears, loads bias
//! registers, runs activation/weight multiplies, converts and stores.
//! Features can be switched off one at a time from a recipe with a block
//! entry `-hmx:NAME` (see [`FEATURES`]), so that one known difference does
//! not hide everything else.
//!
//! Blocks clobber `r2`..`r9`.

use crate::blocks::Block;
use crate::hmx::sm_bits;
use rand::rngs::StdRng;
use rand::Rng;

/// Feature names; bit `i` of the `off` mask disables `FEATURES[i]`.
pub const FEATURES: &[&str] = &[
    "hf",       // activation.hf / weight.hf
    "f8",       // activation.f8 / weight.f8 (v79)
    "fxp",      // activation.ub with every fixed-point weight type
    "w_n",      // weight.n
    "w_n2x",    // weight.n:2x (v73)
    "w_c",      // weight.c
    "w_sc",     // weight.sc
    "w_sm",     // weight.sm
    "w_sbit",   // weight.sbit
    "w_ubit",   // weight.ubit
    "a_deep",   // activation:deep
    "a_single", // activation:single
    "a_above",  // activation:above
    "a_dilate", // activation:dilate
    "cm",       // :cm activation and stores
    "w_after", "w_deep", "w_drop", "w_single", "w_dilate",
    "odd_chan", // channel start/stop that are not multiples of 8
    "cvt_fb",   // convert feedback and type bits in Rs (v73)
    "cvt_sc",   // cvt.ub/uh :sc0 :sc1
    "cvt_uh",   // .uh converts and stores
    "direct",   // mxmem(..):before/after..=acc
    "retain",   // :retain and cvt Rs[0]
    "swap",     // mxswapacc
    "shl",      // acc=mxshl (v68..v75)
    "bias1",    // bias=mxmem(Rs) / mxmem(Rs)=bias
    "usr_fp",   // random USR[21:20]
    "carry",    // blocks that start from the previous block's accumulator
    "spatial",  // unusual spatial masks and offsets
];

/// The `off` mask for the names given as `-hmx:NAME` block entries.
pub fn feature_bit(name: &str) -> Option<u64> {
    FEATURES.iter().position(|f| *f == name).map(|i| 1 << i)
}

const ACT: u32 = 0x0000;
const WGT: u32 = 0x2000;
const BIAS: u32 = 0x4000;
const BIAS_OUT: u32 = 0x4800;
const OUT: u32 = 0x6000;

#[derive(Clone, Copy, PartialEq)]
enum Acc {
    Hf,
    F8,
    Fxp,
}

struct Gen<'a> {
    rng: &'a mut StdRng,
    arch: u32,
    off: u64,
    /// Start of the HMX window.
    base: u32,
    pk: Vec<String>,
}

impl Gen<'_> {
    fn on(&self, name: &str) -> bool {
        self.off & feature_bit(name).expect("known HMX feature") == 0
    }

    /// True with probability `num`/`den` if `name` is enabled.
    fn pick(&mut self, name: &str, num: u32, den: u32) -> bool {
        let hit = self.rng.gen_ratio(num, den);
        hit && self.on(name)
    }

    fn set(&mut self, reg: u32, value: u32) {
        self.pk.push(format!("r{} = ##{:#x}", reg, value));
    }

    fn ins(&mut self, text: impl Into<String>) {
        self.pk.push(text.into());
    }

    fn mask(&mut self) -> u32 {
        if self.rng.gen_ratio(2, 3) || !self.on("spatial") {
            0b11100
        } else {
            self.rng.gen_range(0..32)
        }
    }

    fn usr_mode(&mut self) {
        if !self.pick("usr_fp", 1, 3) {
            return;
        }
        let bits: u32 = self.rng.gen_range(0..4) << 20;
        self.ins("r2 = usr");
        self.ins("r2 = and(r2,##0xffcfffff)");
        self.ins(format!("r2 = or(r2,##{:#x})", bits));
        self.ins("usr = r2");
    }

    fn channels(&mut self) -> (u32, u32) {
        if self.rng.gen_ratio(2, 3) {
            (0, 31)
        } else if self.pick("odd_chan", 1, 3) {
            let a = self.rng.gen_range(0..32u32);
            let b = self.rng.gen_range(0..32u32);
            (a.min(b), a.max(b))
        } else {
            let a = self.rng.gen_range(0..4u32);
            let b = self.rng.gen_range(0..4u32);
            (8 * a.min(b), 8 * a.max(b) + 7)
        }
    }

    /// Weight type and the size in bytes of its weights for one crouton.
    fn weight_type(&mut self, acc: Acc) -> (&'static str, u32) {
        match acc {
            Acc::Hf => ("hf", 2048),
            Acc::F8 => ("f8", 1024),
            Acc::Fxp => {
                let mut types = vec![("b", 1024)];
                for (feature, name, bytes) in [
                    ("w_n", "n", 512),
                    ("w_n2x", "n", 1024),
                    ("w_c", "c", 256),
                    ("w_sc", "sc", 1024),
                    ("w_sm", "sm", 1024),
                    ("w_sbit", "sbit", 128),
                    ("w_ubit", "ubit", 128),
                ] {
                    if self.on(feature) && (feature != "w_n2x" || self.arch >= 73) {
                        types.push((if feature == "w_n2x" { "n2x" } else { name }, bytes));
                    }
                }
                types[self.rng.gen_range(0..types.len())]
            }
        }
    }

    /// One activation/weight packet.
    fn mac(&mut self, acc: Acc) {
        let act = match acc {
            Acc::Hf => "hf",
            Acc::F8 => "f8",
            Acc::Fxp => "ub",
        };
        let mode = match self.rng.gen_range(0..10) {
            0 | 1 if self.on("a_deep") => "deep",
            2 if self.on("a_single") => "single",
            3 if self.on("a_above") => "above",
            4 if self.on("a_dilate") => "dilate",
            _ => "",
        };
        let n: u32 = if mode == "deep" {
            self.rng.gen_range(1..=3)
        } else {
            1
        };
        let cm = acc == Acc::Fxp && mode != "above" && self.pick("cm", 1, 4);
        // `:above:cm` exists as well
        let cm = cm || (acc == Acc::Fxp && mode == "above" && self.pick("cm", 1, 4));

        let crouton = self.rng.gen_range(0..=(4 - n));
        let (start, stop) = self.channels();
        let mask = self.mask();
        let (offset, upper) = match mode {
            "deep" => (0, (n - 1) << 11),
            "single" | "above" | "dilate" => {
                // Offset in the Y direction (the mask's set bits), and the
                // second crouton's distance in Rt[31:11].
                let y = self.rng.gen_range(0..32u32) & mask;
                let other = self.rng.gen_range(0..4u32) as i32 - crouton as i32;
                (sm_bits(y), (other * 2048) as u32)
            }
            _ => {
                let o = if self.pick("spatial", 1, 8) {
                    sm_bits(self.rng.gen_range(0..32))
                } else {
                    0
                };
                (o, 0)
            }
        };
        let act_rs = self.base + ACT + 2048 * crouton + (start << 2) + offset;
        let act_rt = upper | sm_bits(mask) | (stop << 2);

        let (mut wname, bytes) = self.weight_type(acc);
        let two_x = wname == "n2x";
        if two_x {
            wname = "n";
        }
        let wmode = match self.rng.gen_range(0..12) {
            0 if self.on("w_after") => ":after",
            1 if self.on("w_deep") => ":deep",
            2 if self.on("w_drop") => ":drop",
            3 if self.on("w_single") => ":single",
            4 if self.on("w_dilate") => ":dilate",
            _ => "",
        };
        // `:after` follows the other modifiers' place; `:2x` comes first
        let two_x_text = if two_x { ":2x" } else { "" };
        let mut wbytes = bytes * n * if wmode == ":deep" { 2 } else { 1 };
        if self.rng.gen_ratio(1, 8) {
            wbytes = 128 * self.rng.gen_range(1..=16u32);
        }
        let wbytes = wbytes.min(0x2000);
        let slots = (0x2000 - wbytes) / 128;
        let negate = if self.rng.gen_ratio(1, 6) { 1 << 5 } else { 0 };
        let wgt_rs = self.base + WGT + 128 * self.rng.gen_range(0..=slots) + negate;
        let wgt_rt = if self.rng.gen_ratio(1, 10) {
            0
        } else {
            wbytes - 1
        };

        self.set(2, act_rs);
        self.set(3, act_rt);
        self.set(4, wgt_rs);
        self.set(5, wgt_rt);
        let mut a = format!("activation.{} = mxmem(r2,r3)", act);
        if !mode.is_empty() {
            a.push(':');
            a.push_str(mode);
        }
        if cm {
            a.push_str(":cm");
        }
        self.ins(format!(
            "{} ; weight.{} = mxmem(r4,r5){}{}",
            a, wname, two_x_text, wmode
        ));
    }

    fn bias_load(&mut self, set: u32) {
        // Usually one of the seeded bias images, sometimes whatever is in the
        // activation and weight areas.
        let base = if self.rng.gen_ratio(1, 6) {
            self.base + ACT + 256 * self.rng.gen_range(0..64)
        } else {
            self.base + BIAS + 256 * self.rng.gen_range(0..4)
        };
        if self.pick("bias1", 1, 8) {
            let half = 128 * self.rng.gen_range(0..2);
            self.set(6, base + half);
            self.ins("bias = mxmem(r6)");
        } else {
            self.set(6, base + set);
            self.ins("bias = mxmem2(r6)");
        }
    }

    fn bias_store(&mut self, set: u32) {
        let base = self.base + BIAS_OUT + 256 * self.rng.gen_range(0..4);
        if self.pick("bias1", 1, 3) {
            self.set(6, base);
            self.ins("mxmem(r6) = bias");
        } else {
            self.set(6, base + set);
            self.ins("mxmem2(r6) = bias");
        }
    }

    /// Bits of the `cvt` operand.
    fn cvt_rs(&mut self, set: u32, feedback: bool, fp: bool) -> u32 {
        let mut v = set << 12;
        if self.pick("retain", 1, 4) {
            v |= 1;
        }
        if self.rng.gen_ratio(1, 3) {
            v |= 1 << 6;
        }
        if self.rng.gen_ratio(1, 3) {
            v |= 1 << 8;
        }
        if fp && self.on("cvt_fb") {
            if feedback {
                v |= self.rng.gen_range(1..=2) << 2;
                v |= self.rng.gen_range(0..2) << 4;
            }
            if self.rng.gen_ratio(1, 6) {
                v |= 1 << 7;
            }
        }
        v
    }

    fn output(&mut self) {
        let out = self.base + OUT + 2048 * self.rng.gen_range(0..3);
        let mask = self.mask();
        self.set(8, out);
        self.set(9, sm_bits(mask));
    }

    /// A direct `mxmem(..):before/after..=acc` store.
    fn direct_store(&mut self, acc: Acc) {
        let when = if self.rng.gen_bool(0.5) {
            "after"
        } else {
            "before"
        };
        let retain = if self.pick("retain", 1, 4) {
            ":retain"
        } else {
            ""
        };
        let text = if acc == Acc::Fxp {
            let sat = if self.rng.gen_ratio(2, 3) { ":sat" } else { "" };
            if self.pick("cvt_uh", 1, 3) {
                let shape = if self.arch >= 69 && self.rng.gen_bool(0.5) {
                    "2x2"
                } else {
                    "2x1"
                };
                format!("{}{}{}.uh = acc:{}", when, retain, sat, shape)
            } else {
                let cm = if self.pick("cm", 1, 4) { ":cm" } else { "" };
                format!("{}{}{}{}.ub = acc", when, retain, cm, sat)
            }
        } else {
            let pos = if self.rng.gen_ratio(1, 4) { ":pos" } else { "" };
            format!("{}{}{}.hf = acc", when, retain, pos)
        };
        self.output();
        self.ins(format!("mxmem(r8,r9):{}", text));
    }

    /// Convert the accumulator and store the result.
    fn convert(&mut self, acc: Acc, set: u32, feedback: bool) {
        // Feedback is for polynomial (floating point) activations only.
        let rs = self.cvt_rs(set, feedback, acc != Acc::Fxp);
        self.set(7, rs);
        let mut uh_2x2 = false;
        let cvt = match acc {
            Acc::Hf => "cvt.hf = acc(r7)".to_string(),
            Acc::F8 if self.arch >= 81 => "cvt.f8 = acc(r7)".to_string(),
            Acc::F8 => "cvt.hf = acc(r7)".to_string(),
            Acc::Fxp => {
                let sc = if self.pick("cvt_sc", 1, 3) {
                    if self.rng.gen_bool(0.5) {
                        ":sc0"
                    } else {
                        ":sc1"
                    }
                } else {
                    ""
                };
                if self.pick("cvt_uh", 1, 3) {
                    uh_2x2 = self.rng.gen_bool(0.5);
                    if uh_2x2 {
                        "cvt.uh = acc(r7):2x2".to_string()
                    } else {
                        let sc = if self.arch >= 85 { sc } else { "" };
                        format!("cvt.uh = acc(r7):2x1{}", sc)
                    }
                } else {
                    format!("cvt.ub = acc(r7){}", sc)
                }
            }
        };
        let f8 = cvt.starts_with("cvt.f8");
        self.ins(cvt);
        self.output();
        let deep = self.arch >= 79 && self.rng.gen_ratio(1, 5);
        let cm = if !f8 && self.pick("cm", 1, 5) {
            ":cm"
        } else {
            ""
        };
        let store = if uh_2x2 {
            "mxmem(r8,r9):2x2 = cvt".to_string()
        } else if f8 {
            format!("mxmem(r8,r9){}.f8 = cvt", if deep { ":deep" } else { "" })
        } else {
            format!(
                "mxmem(r8,r9){}{} = cvt",
                cm,
                if deep { ":deep" } else { "" }
            )
        };
        self.ins(store);
    }

    fn clear(&mut self, acc: Acc) {
        self.ins(if acc == Acc::Fxp {
            "mxclracc"
        } else {
            "mxclracc.hf"
        });
    }

    fn block(&mut self) -> &'static str {
        let mut kinds = Vec::new();
        if self.on("hf") {
            kinds.extend([Acc::Hf; 3]);
        }
        if self.on("fxp") {
            kinds.extend([Acc::Fxp; 4]);
        }
        if self.on("f8") && self.arch >= 79 {
            kinds.push(Acc::F8);
        }
        if kinds.is_empty() {
            kinds.push(Acc::Fxp);
        }
        let acc = kinds[self.rng.gen_range(0..kinds.len())];
        self.usr_mode();
        if !self.pick("carry", 1, 5) {
            self.clear(acc);
        }
        let set = self.rng.gen_range(0..4);
        self.bias_load(set);
        for _ in 0..self.rng.gen_range(1..=3) {
            self.mac(acc);
        }
        if self.pick("swap", 1, 8) {
            self.ins(if acc == Acc::Fxp {
                "mxswapacc"
            } else {
                "mxswapacc.hf"
            });
        }
        if self.arch <= 75 && self.pick("shl", 1, 8) {
            self.ins("acc = mxshl(acc,#16)");
        }
        // Before v73 there is no convert state: only direct stores.
        let direct = self.arch < 73 || self.pick("direct", 1, 3);
        if direct {
            self.direct_store(acc);
        } else {
            self.convert(acc, set, false);
            if self.rng.gen_ratio(1, 4) {
                let set2 = self.rng.gen_range(0..4);
                self.bias_load(set2);
                self.convert(acc, set2, true);
            }
        }
        if self.rng.gen_ratio(1, 6) {
            self.bias_store(set);
        }
        match acc {
            Acc::Hf => "BLK_hmx_all_hf",
            Acc::F8 => "BLK_hmx_all_f8",
            Acc::Fxp => "BLK_hmx_all_fxp",
        }
    }
}

/// Generate one `hmx_all` block for ISA version `arch` (68, 73, ...).
pub fn gen_block(rng: &mut StdRng, arch: u32, off: u64, base: u32) -> Block {
    let mut g = Gen {
        rng,
        arch,
        off,
        base,
        pk: Vec::new(),
    };
    let tag = g.block();
    Block {
        tag: tag.to_string(),
        lines: g.pk.iter().map(|p| format!("{{ {} }}", p)).collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rand::SeedableRng;

    fn text(arch: u32, off: u64) -> String {
        (0..3000)
            .flat_map(|s| gen_block(&mut StdRng::seed_from_u64(s), arch, off, 0xd904_0000).lines)
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn forms_are_gated_by_version() {
        let v68 = text(68, 0);
        assert!(!v68.contains("cvt") && !v68.contains(":2x }") && v68.contains("mxshl"));
        assert!(!v68.contains(".f8"));
        let v85 = text(85, 0);
        assert!(!v85.contains("mxshl") && v85.contains("cvt.f8") && v85.contains(":2x1:sc0"));
    }

    #[test]
    fn features_can_be_switched_off() {
        let off = feature_bit("w_sm").unwrap() | feature_bit("swap").unwrap();
        let t = text(85, off);
        assert!(!t.contains("weight.sm") && !t.contains("mxswapacc"));
    }
}

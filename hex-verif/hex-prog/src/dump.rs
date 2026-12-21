//! Guest-side register dump.
//!
//! In the default (lldb) mode the debugger reads the registers at each
//! checkpoint. A program built with [`Recipe::direct_dump`] saves them itself:
//! at the `checkpoint` label it stores every compared register into
//! `dump_buf`, prints the record and the `mem_crc` words as one line of hex
//! text through the semihosting `write` call, and restores everything it
//! clobbered, so both emulators can simply be run to completion.
//!
//! The text form is deliberate: hexagon-sim prints a semihosting `write` as a
//! C string, which cuts binary data at the first zero byte.
//!
//! [`Recipe::direct_dump`]: crate::recipe::Recipe::direct_dump

use std::fmt::Write;

/// First word of a record (`"HMVX"` in memory).
pub const MAGIC: u32 = 0x5856_4d48;

/// Every dump line starts with this.
/// An even length, so the halfword stores of the encoder stay aligned.
pub const LINE_PREFIX: &str = "HVRC: ";

/// Bytes of the scalar part of a record: header, r0-r31 and control registers.
pub const SCALAR_BYTES: usize = 256;

/// Byte offset of r0 in a record.
pub const GPR_OFFSET: usize = 8;

/// Bytes per HVX vector (128-byte mode).
pub const VECTOR_BYTES: usize = 128;

/// Vector slots after the scalar part: v0-v31, then q0-q3 expanded to bytes.
pub const VECTOR_SLOTS: usize = 36;

/// Control registers after the GPRs: (name in the comparison, assembler
/// name). Stored as words from [`CTL_OFFSET`].
pub const CTL_REGS: [(&str, &str); 12] = [
    ("p3_0", "p3:0"),
    ("usr", "usr"),
    ("sa0", "sa0"),
    ("lc0", "lc0"),
    ("sa1", "sa1"),
    ("lc1", "lc1"),
    ("m0", "m0"),
    ("m1", "m1"),
    ("ugp", "ugp"),
    ("gp", "gp"),
    ("cs0", "cs0"),
    ("cs1", "cs1"),
];

/// Byte offset of the first control register in a record.
pub const CTL_OFFSET: usize = GPR_OFFSET + 4 * 32;

/// Size of one record.
pub fn record_bytes(hvx: bool) -> usize {
    SCALAR_BYTES + if hvx { VECTOR_SLOTS * VECTOR_BYTES } else { 0 }
}

/// Characters of one dump line: the prefix, two per byte, the newline.
pub fn line_chars(hvx: bool, crc_bytes: usize) -> usize {
    LINE_PREFIX.len() + 2 * (record_bytes(hvx) + crc_bytes) + 1
}

fn hex_loop(out: &mut String, n: usize, src: &str, count: usize) {
    // One table lookup per byte: two characters at once.
    let _ = write!(
        out,
        "    {{ r2 = ##{src} }}\n\
         \x20   {{ r5 = ##{count} }}\n\
         .Ldump_hex{n}:\n\
         \x20   {{ r6 = memub(r2++#1) ; r5 = add(r5,#-1) }}\n\
         \x20   {{ r7 = memuh(r4+r6<<#1) ; p0 = cmp.gt(r5,#0) }}\n\
         \x20   {{ memh(r3++#2) = r7 ; if (p0) jump .Ldump_hex{n} }}\n"
    );
}

/// The code that follows the `checkpoint:` label. `crc_bytes` is the size of
/// the `mem_crc` area (with any thread dump words after it).
pub fn checkpoint_code(hvx: bool, crc_bytes: usize) -> String {
    let rec = record_bytes(hvx);
    let mut s = String::new();
    s.push_str("    { memd(##dump_buf+8) = r1:0 }\n    { r0 = ##dump_buf }\n");
    for k in (2..32).step_by(2) {
        let _ = writeln!(
            s,
            "    {{ memd(r0+#{}) = r{}:{} }}",
            GPR_OFFSET + 4 * k,
            k + 1,
            k
        );
    }
    for (i, (_, asm)) in CTL_REGS.iter().enumerate() {
        let _ = writeln!(s, "    {{ r2 = {asm} }}");
        let _ = writeln!(s, "    {{ memw(r0+#{}) = r2 }}", CTL_OFFSET + 4 * i);
    }
    if hvx {
        let _ = writeln!(s, "    {{ r4 = add(r0,#{SCALAR_BYTES}) }}");
        for v in 0..32 {
            let _ = writeln!(s, "    {{ vmem(r4++#1) = v{v} }}");
        }
        s.push_str("    { r2 = #-1 }\n");
        for q in 0..4 {
            let _ = writeln!(s, "    {{ v0 = vand(q{q},r2) }}");
            s.push_str("    { vmem(r4++#1) = v0 }\n");
        }
        let _ = writeln!(s, "    {{ r4 = add(r0,#{SCALAR_BYTES}) }}");
        s.push_str("    { v0 = vmem(r4+#0) }\n");
    }
    let _ = writeln!(s, "    {{ r4 = ##dump_hextab }}");
    let _ = writeln!(s, "    {{ r3 = ##dump_line+{} }}", LINE_PREFIX.len());
    hex_loop(&mut s, 0, "dump_buf", rec);
    hex_loop(&mut s, 1, "mem_crc", crc_bytes);
    s.push_str("    { r6 = #10 }\n    { memb(r3+#0) = r6 }\n");
    let len = line_chars(hvx, crc_bytes);
    // The host reads the line from memory, not through the data cache.
    let _ = write!(
        s,
        "    {{ r2 = ##dump_line }}\n\
         \x20   {{ r3 = ##dump_line+{len} }}\n\
         .Ldump_clean:\n\
         \x20   {{ dccleaninva(r2) }}\n\
         \x20   {{ r2 = add(r2,#32) }}\n\
         \x20   {{ p0 = cmp.gtu(r3,r2) }}\n\
         \x20   {{ if (p0) jump .Ldump_clean }}\n\
         \x20   {{ r0 = #5 }}\n\
         \x20   {{ r1 = ##dump_args }}\n\
         \x20   {{ trap0(#0) }}\n\
         // The last checkpoint ends the program here: the epilogue of `main`\n\
         // would run on registers the test has overwritten (ugp, ...).\n\
         \x20   {{ p0 = cmp.eq(r28,#1) }}\n\
         \x20   {{ if (!p0) jump .Ldump_resume }}\n\
         \x20   {{ r0 = #0x18 }}\n\
         \x20   {{ r1 = ##dump_exit }}\n\
         \x20   {{ r2 = #0 }}\n\
         \x20   {{ trap0(#0) }}\n\
         .Ldump_resume:\n\
         \x20   {{ r2 = memw(##dump_buf+{CTL_OFFSET}) }}\n\
         \x20   {{ p3:0 = r2 }}\n"
    );
    for (reg, off) in [(2, 16), (4, 24), (6, 32), (8, 40), (0, 8)] {
        let _ = writeln!(
            s,
            "    {{ r{}:{} = memd(##dump_buf+{}) }}",
            reg + 1,
            reg,
            off
        );
    }
    s
}

/// The data the dump code uses: the record buffer, the line buffer and the
/// semihosting `write` arguments.
pub fn data(hvx: bool, crc_bytes: usize) -> String {
    let rec = record_bytes(hvx);
    let len = line_chars(hvx, crc_bytes);
    // Two characters for each byte value, for the encoder.
    let table: String = (0..=255u32).map(|b| format!("{:02x}", b)).collect();
    format!(
        ".balign 128\n\
         .globl dump_buf\n\
         dump_buf:\n\
         \x20   .word {MAGIC:#x}\n\
         \x20   .word {rec}\n\
         \x20   .space {}\n\
         .balign 4\n\
         dump_args:\n\
         \x20   .word 1\n\
         \x20   .word dump_line\n\
         \x20   .word {len}\n\
         dump_exit:\n\
         \x20   .word 0\n\
         dump_hextab:\n\
         \x20   .ascii \"{table}\"\n\
         .balign 32\n\
         dump_line:\n\
         \x20   .ascii \"{LINE_PREFIX}\"\n\
         \x20   .space {}\n",
        rec - 8,
        len + 8
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn record_sizes() {
        assert_eq!(record_bytes(false), 256);
        assert_eq!(record_bytes(true), 256 + 36 * 128);
        // header + 32 GPRs + control registers fit the scalar part
        assert!(CTL_OFFSET + 4 * CTL_REGS.len() <= SCALAR_BYTES);
    }

    #[test]
    fn code_stores_every_register_and_prints_once() {
        let c = checkpoint_code(true, 32);
        assert_eq!(c.matches("memd(r0+#").count(), 15);
        assert_eq!(c.matches("vmem(r4++#1) = v").count(), 36);
        // the write and the exit after the last checkpoint
        assert_eq!(c.matches("trap0").count(), 2);
        assert!(checkpoint_code(false, 32).find("vmem").is_none());
    }

    #[test]
    fn data_matches_the_line_length() {
        let d = data(false, 32);
        assert!(d.contains(&format!(".word {}", line_chars(false, 32))));
        assert_eq!(line_chars(false, 32), 6 + 2 * (256 + 32) + 1);
    }
}

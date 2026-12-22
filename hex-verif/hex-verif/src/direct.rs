//! Parsing of the register dumps a program prints itself (`hex_prog::dump`).
//!
//! Each checkpoint prints one line: `HVRC ` and the hex text of a record (the
//! scalar registers, the HVX registers when the program uses them) followed
//! by the `mem_crc` words. The record is self-describing: its header holds a
//! magic word and its own size, and everything after it is checksum words.

use hex_prog::dump::{
    record_bytes, CTL_OFFSET, CTL_REGS, GPR_OFFSET, LINE_PREFIX, MAGIC, SCALAR_BYTES, VECTOR_BYTES,
};

use crate::lldb_script::{RegisterState, CRC_WORDS};

fn decode_hex(text: &str) -> Option<Vec<u8>> {
    if !text.len().is_multiple_of(2) {
        return None;
    }
    text.as_bytes()
        .chunks(2)
        .map(|p| {
            let hi = (p[0] as char).to_digit(16)?;
            let lo = (p[1] as char).to_digit(16)?;
            Some((hi * 16 + lo) as u8)
        })
        .collect()
}

fn word(b: &[u8], off: usize) -> u32 {
    u32::from_le_bytes([b[off], b[off + 1], b[off + 2], b[off + 3]])
}

/// Hex of a little-endian byte string as one number, most significant first.
fn wide_hex(bytes: &[u8]) -> String {
    let mut s = String::from("0x");
    for b in bytes.iter().rev() {
        s.push_str(&format!("{:02x}", b));
    }
    s
}

/// Turn one decoded line into a register state; `None` when it is not a
/// well-formed record.
fn parse_record(bytes: &[u8]) -> Option<RegisterState> {
    if bytes.len() < SCALAR_BYTES || word(bytes, 0) != MAGIC {
        return None;
    }
    let rec = word(bytes, 4) as usize;
    // Only the two layouts the guest emits (scalar, scalar + vectors) are
    // well-formed; anything else would index past the record below.
    if (rec != record_bytes(false) && rec != record_bytes(true))
        || bytes.len() < rec
        || !(bytes.len() - rec).is_multiple_of(4)
    {
        return None;
    }
    let mut regs: Vec<(String, String)> = Vec::new();
    for r in 0..32 {
        regs.push((
            format!("r{}", r),
            format!("0x{:08x}", word(bytes, GPR_OFFSET + 4 * r)),
        ));
    }
    for (i, (name, _)) in CTL_REGS.iter().enumerate() {
        regs.push((
            name.to_string(),
            format!("0x{:08x}", word(bytes, CTL_OFFSET + 4 * i)),
        ));
    }
    if rec > SCALAR_BYTES {
        let slot = |n: usize| &bytes[SCALAR_BYTES + n * VECTOR_BYTES..][..VECTOR_BYTES];
        for v in 0..32 {
            regs.push((format!("v{}", v), wide_hex(slot(v))));
        }
        // A predicate was expanded to one 0x00/0xff byte per predicate bit.
        for q in 0..4 {
            let mut bits = vec![0u8; VECTOR_BYTES / 8];
            for (i, b) in slot(32 + q).iter().enumerate() {
                if b & 1 != 0 {
                    bits[i / 8] |= 1 << (i % 8);
                }
            }
            regs.push((format!("q{}", q), wide_hex(&bits)));
        }
    }
    for (i, w) in bytes[rec..].chunks(4).enumerate() {
        let name = if i < CRC_WORDS {
            format!("crc{}", i)
        } else {
            format!("thr{}", i - CRC_WORDS)
        };
        regs.push((
            name,
            format!("0x{:08x}", u32::from_le_bytes([w[0], w[1], w[2], w[3]])),
        ));
    }
    Some(RegisterState { registers: regs })
}

/// All register dumps in an emulator's output, in the order printed. Lines
/// that are not well-formed records (a truncated line at a crash) are skipped.
pub fn parse_direct_output(text: &str) -> Vec<RegisterState> {
    text.lines()
        .filter_map(|l| l.trim().strip_prefix(LINE_PREFIX))
        .filter_map(|h| decode_hex(h.trim()))
        .filter_map(|b| parse_record(&b))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(hvx: bool) -> Vec<u8> {
        let rec = hex_prog::dump::record_bytes(hvx);
        let mut b = vec![0u8; rec];
        b[0..4].copy_from_slice(&MAGIC.to_le_bytes());
        b[4..8].copy_from_slice(&(rec as u32).to_le_bytes());
        b[GPR_OFFSET + 4 * 5..][..4].copy_from_slice(&0xdead_beefu32.to_le_bytes());
        for i in 0..CRC_WORDS as u32 {
            b.extend_from_slice(&(0x100 + i).to_le_bytes());
        }
        b
    }

    fn line(b: &[u8]) -> String {
        let hex: String = b.iter().map(|x| format!("{:02x}", x)).collect();
        format!("{}{}", LINE_PREFIX, hex)
    }

    fn get<'a>(s: &'a RegisterState, n: &str) -> &'a str {
        &s.registers.iter().find(|(k, _)| k == n).unwrap().1
    }

    #[test]
    fn parses_scalar_record_and_checksums() {
        let text = format!("noise\n{}\nDone!\n", line(&record(false)));
        let states = parse_direct_output(&text);
        assert_eq!(states.len(), 1);
        assert_eq!(get(&states[0], "r5"), "0xdeadbeef");
        assert_eq!(get(&states[0], "crc7"), "0x00000107");
        assert!(states[0].registers.iter().all(|(n, _)| !n.starts_with('v')));
    }

    #[test]
    fn vectors_and_predicates() {
        let mut b = record(true);
        b[SCALAR_BYTES + 3 * VECTOR_BYTES] = 0x7f;
        // q1: bits 0 and 9 set
        b[SCALAR_BYTES + 33 * VECTOR_BYTES] = 0xff;
        b[SCALAR_BYTES + 33 * VECTOR_BYTES + 9] = 0xff;
        let states = parse_direct_output(&line(&b));
        assert!(get(&states[0], "v3").ends_with("7f"));
        assert_eq!(get(&states[0], "v3").len(), 2 + 256);
        assert!(get(&states[0], "q1").ends_with("0201"));
    }

    #[test]
    fn a_dump_converts_to_a_state_archive_and_back() {
        let b = record(true);
        let states = parse_direct_output(&line(&b));
        let text = hex_prog::state::ArchivedState::to_toml(
            &states[0].registers,
            hex_prog::state::Mode::User,
            "test",
        );
        let st = hex_prog::state::ArchivedState::from_toml_str("t", &text).unwrap();
        assert_eq!(st.mode, hex_prog::state::Mode::User);
        assert_eq!(st.gpr(5), Some(0xdead_beef));
        assert_eq!(st.vectors.len(), 32);
        assert_eq!(st.preds.len(), 4);
        // Checksum words are not registers.
        assert!(!text.contains("crc"));
    }

    #[test]
    fn extra_words_are_thread_dumps() {
        let mut b = record(false);
        b.extend_from_slice(&7u32.to_le_bytes());
        let states = parse_direct_output(&line(&b));
        assert_eq!(get(&states[0], "thr0"), "0x00000007");
    }

    #[test]
    fn a_corrupt_record_size_is_skipped_not_a_panic() {
        // A size between the scalar and the vector record, with enough bytes
        // after it for the length checks but not for the vector slots.
        let mut b = record(false);
        b[4..8].copy_from_slice(&300u32.to_le_bytes());
        b.resize(300, 0);
        assert!(parse_direct_output(&line(&b)).is_empty());
        // And one larger than the vector record.
        let mut b = record(true);
        let big = hex_prog::dump::record_bytes(true) as u32 + 4;
        b[4..8].copy_from_slice(&big.to_le_bytes());
        assert!(parse_direct_output(&line(&b)).is_empty());
    }

    #[test]
    fn damaged_lines_are_skipped() {
        let good = line(&record(false));
        let text = format!(
            "{}\n{}\nHVRC zz\nHVRC 0102\n",
            &good[..good.len() - 3],
            good
        );
        assert_eq!(parse_direct_output(&text).len(), 1);
    }
}

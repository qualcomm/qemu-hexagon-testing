//! Probe which synthesized packets the assembler accepts.
//!
//! Usage: `probe_packets <instructions.json> <recipe.toml> <count> <hexagon-clang> <work-dir>`
//!
//! Synthesizes `count` packets with the recipe's synthesizer, assembles them
//! all in one run (`-ferror-limit=0`), and prints, per multiset of
//! instruction types, how many packets assembled and how many were
//! rejected. Used to derive the packet-resource rules in
//! `hex-packet/src/resource.rs` from the assembler rather than from memory.

use std::collections::BTreeMap;
use std::process::Command;

use hex_instset::database::InstructionDb;
use hex_packet::synthesizer::PacketSynthesizer;
use hex_prog::recipe_file::RecipeFile;
use hex_prog::template::synth_config_for;
use rand::rngs::StdRng;
use rand::SeedableRng;

fn main() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().collect();
    anyhow::ensure!(
        args.len() == 6,
        "usage: probe_packets <instset> <recipe> <count> <clang> <dir>"
    );
    let db = InstructionDb::load_from_json(std::path::Path::new(&args[1]))?;
    let recipe = RecipeFile::load(std::path::Path::new(&args[2]))?.into_recipe(0)?;
    let count: usize = args[3].parse()?;
    let work = std::path::Path::new(&args[5]);
    std::fs::create_dir_all(work)?;

    let synth = PacketSynthesizer::new(&db, synth_config_for(&recipe));
    let mut rng = StdRng::seed_from_u64(7);
    let mut src = String::from(".text\n");
    let mut keys: Vec<String> = Vec::new();
    let mut texts: Vec<String> = Vec::new();
    for _ in 0..count {
        let p = synth.synthesize_packet(&mut rng)?;
        let mut types: Vec<&str> = p.insns.iter().map(|i| i.def.itype.as_str()).collect();
        types.sort();
        keys.push(types.join(" + "));
        let line = p.to_asm();
        src.push_str(&line);
        src.push('\n');
        texts.push(line);
    }
    let s_path = work.join("probe.s");
    std::fs::write(&s_path, &src)?;
    let mut cmd = Command::new(&args[4]);
    cmd.args(["-c", "-mv73", "-ferror-limit=0"]);
    if recipe.hvx {
        cmd.arg("-mhvx");
    }
    let out = cmd
        .arg(&s_path)
        .arg("-o")
        .arg(work.join("probe.o"))
        .output()?;
    let stderr = String::from_utf8_lossy(&out.stderr);

    // Source line N (1-based) holds packet N-2 (line 1 is `.text`).
    let mut bad: BTreeMap<usize, String> = BTreeMap::new();
    for l in stderr.lines() {
        if let Some(rest) = l.strip_prefix(&format!("{}:", s_path.display())) {
            let mut it = rest.splitn(3, ':');
            if let (Some(line), Some(_col), Some(msg)) = (it.next(), it.next(), it.next()) {
                if msg.contains("error") {
                    if let Ok(n) = line.parse::<usize>() {
                        if n >= 2 {
                            bad.insert(n - 2, msg.trim().to_string());
                        }
                    }
                }
            }
        }
    }

    let mut table: BTreeMap<&str, (usize, usize)> = BTreeMap::new();
    for (i, k) in keys.iter().enumerate() {
        let e = table.entry(k.as_str()).or_default();
        if bad.contains_key(&i) {
            e.1 += 1;
        } else {
            e.0 += 1;
        }
    }
    println!("{} packets, {} rejected", count, bad.len());
    for (k, (ok, nok)) in &table {
        println!("{:>5} ok {:>5} bad  {}", ok, nok, k);
    }
    if std::env::var("SHOW_BAD").is_ok() {
        for (i, msg) in bad.iter().take(40) {
            println!("BAD {} -- {}", texts[*i].trim(), msg);
        }
    }
    Ok(())
}

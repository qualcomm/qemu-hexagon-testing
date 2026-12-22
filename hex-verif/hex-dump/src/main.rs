//! Build the Hexagon instruction database from LLVM tablegen sources.
//!
//! This binary parses `HexagonDepInstrInfo.td` from the LLVM source tree
//! and writes a JSON instruction database (`instructions.json`) used by
//! the rest of the hex-verif toolchain.
//!
//! # Usage
//!
//! ```sh
//! hex-dump --llvm-project /path/to/llvm-project -o instructions.json
//! ```
//!
//! The `--llvm-project` path should point to the root of an llvm-project
//! checkout. The tool reads from
//! `<llvm-project>/llvm/lib/Target/Hexagon/HexagonDepInstrInfo.td`.

use std::path::PathBuf;

use anyhow::{Context, Result};
use clap::Parser;

use hex_dump::{parser, types};

#[derive(Parser)]
#[command(
    name = "hex-dump",
    about = "Parse Hexagon tablegen into JSON instruction database"
)]
struct Cli {
    /// Path to the llvm-project source tree.
    #[arg(long)]
    llvm_project: PathBuf,

    /// Output JSON file path.
    #[arg(short, long, default_value = "instructions.json")]
    output: PathBuf,
}

/// Record which LLVM tree the database was built from.
fn provenance(llvm_project: &std::path::Path, td_path: &std::path::Path) -> types::Provenance {
    let run = |cmd: &str, args: &[&str]| {
        std::process::Command::new(cmd)
            .args(args)
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
    };
    let root = llvm_project.to_string_lossy().into_owned();
    let git = |args: &[&str]| {
        let mut a = vec!["-C", root.as_str()];
        a.extend_from_slice(args);
        run("git", &a)
    };
    // A tree unpacked inside another repository (a build directory, say)
    // answers `git rev-parse` with that repository's revision, which says
    // nothing about LLVM: only trust git when the tree is its own root.
    let own_repo = git(&["rev-parse", "--show-toplevel"])
        .and_then(|top| {
            Some((
                std::fs::canonicalize(top).ok()?,
                std::fs::canonicalize(llvm_project).ok()?,
            ))
        })
        .is_some_and(|(top, here)| top == here);
    types::Provenance {
        source_file: td_path
            .strip_prefix(llvm_project)
            .unwrap_or(td_path)
            .display()
            .to_string(),
        llvm_revision: own_repo.then(|| git(&["rev-parse", "HEAD"])).flatten(),
        llvm_dirty: own_repo
            .then(|| git(&["status", "--porcelain", "--untracked-files=no"]).map(|s| !s.is_empty()))
            .flatten(),
        source_sha256: run("sha256sum", &[&td_path.to_string_lossy()])
            .and_then(|o| o.split_whitespace().next().map(str::to_string)),
        generator_version: env!("CARGO_PKG_VERSION").to_string(),
    }
}

fn main() -> Result<()> {
    let cli = Cli::parse();

    let td_path = cli
        .llvm_project
        .join("llvm/lib/Target/Hexagon/HexagonDepInstrInfo.td");

    let content = std::fs::read_to_string(&td_path)
        .with_context(|| format!("Failed to read {}", td_path.display()))?;

    eprintln!("Parsing {}...", td_path.display());
    let mut dump = parser::parse_tablegen(&content)?;
    dump.provenance = Some(provenance(&cli.llvm_project, &td_path));

    eprintln!(
        "Parsed {} defs total, {} real instructions after filtering",
        dump.total_parsed,
        dump.instructions.len()
    );

    let json = serde_json::to_string_pretty(&dump)?;
    std::fs::write(&cli.output, &json)
        .with_context(|| format!("Failed to write {}", cli.output.display()))?;

    eprintln!("Wrote {}", cli.output.display());
    Ok(())
}

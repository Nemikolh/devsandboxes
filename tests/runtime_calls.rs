//! A container engine is reached through `Backend::command` or
//! `Backend::engine` (docs/architecture/runtimes.md, *Backend*): its binary's
//! name alone needn't reach it, so nothing outside `src/runtime/` asks for it
//! (a message names the runtime with `Backend::name`), and nothing inside
//! spawns it bare.

use std::fs;
use std::path::{Path, PathBuf};

fn rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            rust_files(&path, out);
        } else if path.extension().is_some_and(|e| e == "rs") {
            out.push(path);
        }
    }
}

fn bare(line: &str, in_runtime: bool) -> bool {
    let line: String = line.split_whitespace().collect();
    let asks = [".bin()", "Backend::bin"].iter().any(|p| line.contains(p));
    match in_runtime {
        true => line.contains("Command::new(") && (asks || line.contains(".bin)")),
        false => asks,
    }
}

#[test]
fn the_engines_binary_is_never_spawned_bare() {
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut files = Vec::new();
    rust_files(&src, &mut files);
    assert!(files.iter().any(|f| f.ends_with("runtime/mod.rs")), "scans the tree");
    let mut found = Vec::new();
    for file in &files {
        let in_runtime = file.starts_with(src.join("runtime"));
        for (n, line) in fs::read_to_string(file).unwrap().lines().enumerate() {
            if bare(line, in_runtime) {
                found.push(format!("{}:{}: {}", file.display(), n + 1, line.trim()));
            }
        }
    }
    assert!(found.is_empty(), "use `Backend::command` or `Backend::engine`:\n{}", found.join("\n"));
}

#[test]
fn what_counts_as_bare() {
    assert!(bare("let mut cmd = Command::new(backend().bin());", false));
    assert!(bare("            .bin()", false));
    assert!(bare("Command::new(self.bin())", true));
    assert!(bare("std::process::Command::new(self.bin)", true));
    assert!(!bare("on_path(super::backend().bin(), path)", true));
    assert!(!bare("rt.command().args(argv)", false));
}

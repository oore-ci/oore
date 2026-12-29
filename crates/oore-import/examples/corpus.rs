//! Runs an import over many repositories to see what breaks:
//! `cargo run -p oore-import --example corpus -- <folder>...`. Each folder
//! is searched for setups; `-v` prints every file and its notes.

use std::fs;
use std::path::{Path, PathBuf};

use oore_import::{FILES, FOLDERS, Repo, import};

fn load(dir: &Path) -> Repo {
    let mut repo = Repo::default();
    for file in FILES {
        if let Ok(text) = fs::read_to_string(dir.join(file)) {
            repo.add(file, text);
        }
    }
    for folder in FOLDERS {
        let Ok(entries) = fs::read_dir(dir.join(folder)) else {
            continue;
        };
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if let Ok(text) = fs::read_to_string(entry.path()) {
                repo.add(format!("{folder}/{name}"), text);
            }
        }
    }
    repo
}

fn roots(dir: &Path, out: &mut Vec<PathBuf>, depth: usize) {
    if !oore_import::detect(&load(dir)).is_empty() {
        out.push(dir.to_path_buf());
    }
    if depth == 0 {
        return;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        if entry.path().is_dir() && name != ".git" && name != "node_modules" {
            roots(&entry.path(), out, depth - 1);
        }
    }
}

fn main() {
    let mut verbose = false;
    let mut dirs = Vec::new();
    for arg in std::env::args().skip(1) {
        if arg == "-v" {
            verbose = true;
        } else {
            roots(Path::new(&arg), &mut dirs, 6);
        }
    }
    dirs.sort();
    let (mut ok, mut failed) = (0, 0);
    for dir in dirs {
        let repo = load(&dir);
        for source in oore_import::detect(&repo) {
            match import(&repo, Some(source)) {
                Ok(imported) => {
                    ok += 1;
                    println!(
                        "ok    {} [{}] {} workflows, {} notes",
                        dir.display(),
                        source.key(),
                        imported.flows.len(),
                        imported.notes.len()
                    );
                    if verbose {
                        println!("{}", imported.yaml);
                        for note in &imported.notes {
                            println!(
                                "  {:?} [{}] {}",
                                note.kind,
                                note.workflows.join(","),
                                note.text
                            );
                            if let Some(command) = &note.command {
                                println!("      $ {command}");
                            }
                        }
                        println!();
                    }
                }
                Err(error) => {
                    failed += 1;
                    println!("FAIL  {} [{}] {error}", dir.display(), source.key());
                }
            }
        }
    }
    println!("{ok} imported, {failed} failed");
}

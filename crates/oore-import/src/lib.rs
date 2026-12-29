//! Reads the build setup of another CI from a repository and writes the
//! `.oore.yaml` that does the same on Oore, with a list of what a person
//! still has to do and what could not be carried over.
//!
//! An import is pure: files in, text and notes out. It never sees a key or a
//! password, and the file it returns has passed the runner's schema.

mod assemble;
mod codemagic;
mod emit;
mod fastlane;
pub mod model;
mod ruby;
mod shell;
mod stores;
mod yaml;

pub use emit::SCHEMA_LINE;
pub use model::{Flow, Imported, Note, NoteKind, Platform, Repo, Source};

use model::Notes;

/// The files an import reads when they exist, relative to the repository.
pub const FILES: [&str; 9] = [
    codemagic::FILE,
    "fastlane/Fastfile",
    "android/fastlane/Fastfile",
    "ios/fastlane/Fastfile",
    "pubspec.yaml",
    "package.json",
    "Gemfile",
    "android/Gemfile",
    "ios/Gemfile",
];

/// Folders whose `.yml` and `.yaml` files an import reads.
pub const FOLDERS: [&str; 0] = [];

/// The setups this repository has, in the order an import prefers them.
pub fn detect(repo: &Repo) -> Vec<Source> {
    let mut found = Vec::new();
    if repo.has(codemagic::FILE) {
        found.push(Source::Codemagic);
    }
    if fastlane::PLACES.iter().any(|(_, path)| repo.has(path)) {
        found.push(Source::Fastlane);
    }
    found
}

/// Reads one CI's setup and writes the file. `source` picks the CI; without
/// it, the first one `detect` finds is read.
pub fn import(repo: &Repo, source: Option<Source>) -> Result<Imported, String> {
    let found = detect(repo);
    let source = match source {
        Some(source) if found.contains(&source) => source,
        Some(source) => return Err(format!("this folder has no {} setup", source.title())),
        None => *found.first().ok_or_else(|| {
            "no Codemagic, Bitrise, GitHub Actions or fastlane setup found here".to_string()
        })?,
    };
    let mut notes = Notes::default();
    let (flows, read) = match source {
        Source::Codemagic => codemagic::import(repo, &mut notes)?,
        Source::Fastlane => fastlane::import(repo, &mut notes)?,
        other => return Err(format!("{} is not read yet", other.title())),
    };
    if flows.iter().all(|flow| flow.targets.is_empty()) {
        return Err(format!(
            "{} has no step that builds an Android, iOS or macOS app, so there is nothing for Oore to build",
            read.join(", ")
        ));
    }
    let yaml = emit::file(source, &read, &flows);
    oore_contract::parse_repository_config(&yaml).map_err(|error| {
        format!("the file written from {} is not valid ({error}). This is a bug in oore import; please report it with the file.", read.join(", "))
    })?;
    Ok(Imported {
        source,
        read,
        flows,
        notes: notes.into_sorted(),
        yaml,
    })
}

//! Reads the build setup of another CI from a repository and writes the
//! `.oore.yaml` that does the same on Oore, with a list of what a person
//! still has to do and what could not be carried over.
//!
//! An import is pure: files in, text and notes out. It never sees a key or a
//! password, and the file it returns has passed the runner's schema.

mod assemble;
mod bitrise;
mod codemagic;
mod emit;
mod expr;
mod fastlane;
mod github;
pub mod model;
mod ruby;
mod shell;
mod stores;
mod yaml;

pub use emit::SCHEMA_LINE;
pub use model::{Flow, Imported, Note, NoteKind, Platform, Repo, Source};

use model::Notes;

/// The files an import reads when they exist, relative to the repository.
pub const FILES: [&str; 10] = [
    codemagic::FILE,
    bitrise::FILE,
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
pub const FOLDERS: [&str; 1] = [github::DIR];

/// A folder whose subfolders hold one of these files each: the actions a
/// repository wrote for its own workflows.
pub const NESTED: (&str, [&str; 2]) = (github::ACTIONS_DIR, ["action.yml", "action.yaml"]);

/// Loads what an import reads from a folder on disk.
pub fn read_folder(dir: &std::path::Path) -> Repo {
    let mut repo = Repo::default();
    let mut add = |path: String| {
        if let Ok(text) = std::fs::read_to_string(dir.join(&path)) {
            repo.add(path, text);
        }
    };
    for file in FILES {
        add(file.to_string());
    }
    let included = std::fs::read_to_string(dir.join(bitrise::FILE))
        .map(|text| bitrise::included(&text))
        .unwrap_or_default();
    for file in included {
        // Only files inside the folder: an include is text from the repository.
        if !file.starts_with('/') && !file.split('/').any(|part| part == "..") {
            add(file);
        }
    }
    let names = |folder: &str| -> Vec<String> {
        std::fs::read_dir(dir.join(folder))
            .map(|entries| {
                entries
                    .flatten()
                    .map(|entry| entry.file_name().to_string_lossy().into_owned())
                    .collect()
            })
            .unwrap_or_default()
    };
    for folder in FOLDERS {
        for name in names(folder) {
            add(format!("{folder}/{name}"));
        }
    }
    let (folder, files) = NESTED;
    for name in names(folder) {
        for file in files {
            add(format!("{folder}/{name}/{file}"));
        }
    }
    repo
}

/// The most workflows one `.oore.yaml` may hold.
const MAX_WORKFLOWS: usize = 32;

/// The setups this repository has, in the order an import prefers them.
pub fn detect(repo: &Repo) -> Vec<Source> {
    let mut found = Vec::new();
    if repo.has(codemagic::FILE) {
        found.push(Source::Codemagic);
    }
    if repo.has(bitrise::FILE) {
        found.push(Source::Bitrise);
    }
    let workflows = repo
        .in_dir(github::DIR)
        .any(|(path, _)| path.ends_with(".yml") || path.ends_with(".yaml"));
    if workflows {
        found.push(Source::Github);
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
        Source::Github => github::import(repo, &mut notes)?,
        Source::Fastlane => fastlane::import(repo, &mut notes)?,
        Source::Bitrise => bitrise::import(repo, &mut notes)?,
    };
    let mut flows = flows;
    let flutter = repo
        .get("pubspec.yaml")
        .is_some_and(|pubspec| pubspec.contains("flutter:"))
        || flows
            .iter()
            .any(|flow| flow.steps().any(|step| step.run.contains("flutter ")));
    if !flows.is_empty() && flutter && flows.iter().all(|flow| flow.targets.is_empty()) {
        // A file must build something. A setup that only tests keeps its
        // workflows, next to one build that nothing starts by itself.
        let name = assemble::workflow_key(
            "build",
            &flows
                .iter()
                .map(|flow| flow.name.clone())
                .collect::<Vec<_>>(),
        );
        let mut flow = Flow {
            name: name.clone(),
            ..Flow::default()
        };
        flow.target_mut(Platform::Android).build = "flutter build apk --debug".to_string();
        flows.push(flow);
        notes.add(
            NoteKind::Check,
            None,
            format!("This setup only tests and checks the code, and an Oore file must build an app. The workflow `{name}` was added for that: a debug Android build that starts by hand. Change it to the build you want."),
        );
    }
    if flows.iter().all(|flow| flow.targets.is_empty()) {
        let only = if flows.is_empty() {
            ""
        } else {
            " Its workflows only test or check the code."
        };
        return Err(format!(
            "{} has no step that builds an Android, iOS or macOS app, and an Oore file needs one.{only} Start a file with `oore init`, then add those steps to it.",
            if read.is_empty() {
                "This setup".to_string()
            } else {
                read.join(", ")
            }
        ));
    }
    if flows.len() > MAX_WORKFLOWS {
        // Keep the ones that build and start by themselves; a file holds 32.
        let rank = |flow: &Flow| match (flow.targets.is_empty(), flow.on.is_empty()) {
            (false, false) => 0,
            (false, true) => 1,
            (true, false) => 2,
            (true, true) => 3,
        };
        let mut order: Vec<usize> = (0..flows.len()).collect();
        order.sort_by_key(|index| (rank(&flows[*index]), *index));
        let cut: std::collections::BTreeSet<usize> =
            order[MAX_WORKFLOWS..].iter().copied().collect();
        let names: Vec<String> = cut.iter().map(|index| flows[*index].name.clone()).collect();
        let mut index = 0;
        flows.retain(|_| {
            index += 1;
            !cut.contains(&(index - 1))
        });
        notes.drop_workflows(&names);
        notes.add(
            NoteKind::Dropped,
            None,
            format!(
                "An Oore file holds {MAX_WORKFLOWS} workflows and this setup has {}. Left out, those that build nothing or have no trigger first: {}.",
                MAX_WORKFLOWS + names.len(),
                names.join(", ")
            ),
        );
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

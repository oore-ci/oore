//! `oore import`: read the build setup another CI left in a repository and
//! write the `.oore.yaml` that does the same, with what is left to do.
//!
//! The reading is `oore-import`'s; this file loads the files, writes the
//! result and prints the report.

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, bail};
use clap::{Args, ValueEnum};
use oore_import::{Flow, Imported, Note, NoteKind, Platform, Repo, Source};

use crate::cli_contract::print_json;

#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum FromArg {
    Codemagic,
    Bitrise,
    Github,
    Fastlane,
}

impl From<FromArg> for Source {
    fn from(from: FromArg) -> Self {
        match from {
            FromArg::Codemagic => Source::Codemagic,
            FromArg::Bitrise => Source::Bitrise,
            FromArg::Github => Source::Github,
            FromArg::Fastlane => Source::Fastlane,
        }
    }
}

#[derive(Debug, Args)]
pub struct ImportArgs {
    /// The app's repository folder.
    #[arg(default_value = ".")]
    pub dir: PathBuf,
    /// The CI to read, when the folder has the setup of more than one.
    #[arg(long, value_enum)]
    pub from: Option<FromArg>,
    /// The app's name in Oore, to put into the commands the report prints.
    #[arg(long)]
    pub app: Option<String>,
    /// Replace an existing `.oore.yaml`.
    #[arg(long)]
    pub force: bool,
    /// Print the file instead of writing it. The report goes to stderr.
    #[arg(long)]
    pub print: bool,
    /// Print `{"source", "read", "written_to", "yaml", "workflows", "todo",
    /// "check", "dropped", "builtin", "also_found"}` instead of the report.
    #[arg(long)]
    pub json: bool,
}

/// The files of `dir` that an import reads.
pub fn load(dir: &Path) -> anyhow::Result<Repo> {
    if !dir.is_dir() {
        bail!("{} is not a folder", dir.display());
    }
    let mut repo = Repo::default();
    for file in oore_import::FILES {
        match fs::read_to_string(dir.join(file)) {
            Ok(text) => repo.add(file, text),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            // A folder or a binary file under that name is not a setup.
            Err(_) => {}
        }
    }
    for folder in oore_import::FOLDERS {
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
    Ok(repo)
}

fn publishes(flow: &Flow) -> Vec<String> {
    let mut out = Vec::new();
    for (_, target) in &flow.targets {
        if let Some(play) = &target.publish.play {
            out.push(format!("Google Play ({})", play.track));
        }
        if let Some(store) = &target.publish.app_store {
            out.push(
                if store.app_store {
                    "the App Store"
                } else {
                    "TestFlight"
                }
                .to_string(),
            );
        }
    }
    out
}

fn step_count(flow: &Flow) -> usize {
    flow.steps().count()
}

/// What a workflow does, in a few words.
fn summary(flow: &Flow) -> String {
    let platforms: Vec<&str> = flow
        .targets
        .iter()
        .map(|(platform, _)| platform.title())
        .collect();
    let steps = match step_count(flow) {
        0 => String::new(),
        1 => "1 step".to_string(),
        n => format!("{n} steps"),
    };
    let mut parts = Vec::new();
    if platforms.is_empty() {
        parts.push(format!("{steps}, no build"));
    } else {
        parts.push(format!("builds {}", join_and(&platforms)));
        if !steps.is_empty() {
            parts.push(steps);
        }
    }
    let stores = publishes(flow);
    if !stores.is_empty() {
        parts.push(format!("sends it to {}", stores.join(" and ")));
    }
    parts.join(", ")
}

fn join_and(items: &[&str]) -> String {
    match items {
        [] => String::new(),
        [one] => (*one).to_string(),
        [rest @ .., last] => format!("{} and {last}", rest.join(", ")),
    }
}

/// The command with the app's name in place of `<app>`.
fn with_app(command: &str, app: Option<&str>) -> String {
    match app {
        Some(app)
            if app
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_') =>
        {
            command.replace("<app>", app)
        }
        Some(app) => command.replace("<app>", &format!("'{}'", app.replace('\'', "'\\''"))),
        None => command.to_string(),
    }
}

fn about(note: &Note, many: bool) -> String {
    if note.workflows.is_empty() || !many {
        String::new()
    } else {
        format!("{}: ", note.workflows.join(", "))
    }
}

/// The report a person reads after an import.
pub fn report(
    imported: &Imported,
    written_to: Option<&Path>,
    also: &[Source],
    app: Option<&str>,
) -> String {
    let many = imported.flows.len() > 1;
    let mut out = format!(
        "Read {} ({}).\n",
        imported.read.join(", "),
        imported.source.title()
    );
    match written_to {
        Some(path) => out.push_str(&format!("Wrote {}. It is valid.\n", path.display())),
        None => out.push_str("The file is valid.\n"),
    }
    out.push('\n');
    let width = imported
        .flows
        .iter()
        .map(|flow| flow.name.len())
        .max()
        .unwrap_or(0);
    for flow in &imported.flows {
        if many {
            out.push_str(&format!("  {:width$}  {}\n", flow.name, summary(flow)));
        } else {
            out.push_str(&format!("  It {}.\n", summary(flow)));
        }
    }
    let of = |kind: NoteKind| imported.notes.iter().filter(move |note| note.kind == kind);
    if of(NoteKind::Todo).next().is_some() {
        out.push_str("\nBefore the first build\n");
        for (at, note) in of(NoteKind::Todo).enumerate() {
            out.push_str(&format!(
                "  {}. {}{}\n",
                at + 1,
                about(note, many),
                note.text
            ));
            if let Some(command) = &note.command {
                out.push_str(&format!("       {}\n", with_app(command, app)));
            }
        }
    }
    if of(NoteKind::Check).next().is_some() {
        out.push_str("\nChanged on the way, worth a look\n");
        for note in of(NoteKind::Check) {
            out.push_str(&format!("  - {}{}\n", about(note, many), note.text));
        }
    }
    if of(NoteKind::Dropped).next().is_some() {
        out.push_str("\nNot carried over\n");
        for note in of(NoteKind::Dropped) {
            out.push_str(&format!("  - {}{}\n", about(note, many), note.text));
        }
    }
    let builtin: Vec<&str> = of(NoteKind::Builtin)
        .map(|note| note.text.as_str())
        .collect();
    if !builtin.is_empty() {
        out.push_str(&format!(
            "\nLeft out because Oore does it itself: {}.\n",
            builtin.join("; ")
        ));
    }
    if !also.is_empty() {
        let names: Vec<&str> = also.iter().map(|source| source.title()).collect();
        out.push_str(&format!(
            "\nThis folder also has a {} setup. Read it instead with --from {}.\n",
            join_and(&names),
            also[0].key()
        ));
    }
    out.push_str(
        "\nNext: see the steps of each workflow with oore pipeline plan, commit the file, and add the app with oore app add.\n",
    );
    out
}

fn notes_json(imported: &Imported, kind: NoteKind, app: Option<&str>) -> Vec<serde_json::Value> {
    imported
        .notes
        .iter()
        .filter(|note| note.kind == kind)
        .map(|note| {
            let mut value = serde_json::json!({ "text": note.text, "workflows": note.workflows });
            if let Some(command) = &note.command {
                value["command"] = with_app(command, app).into();
            }
            value
        })
        .collect()
}

fn platform_keys(flow: &Flow) -> Vec<&'static str> {
    flow.targets
        .iter()
        .map(|(platform, _)| Platform::key(*platform))
        .collect()
}

pub fn handle_import(args: ImportArgs) -> anyhow::Result<()> {
    let repo = load(&args.dir)?;
    let found = oore_import::detect(&repo);
    let source = args.from.map(Source::from);
    let imported = oore_import::import(&repo, source).map_err(|error| {
        anyhow::anyhow!("{error}. oore import reads codemagic.yaml, bitrise.yml, .github/workflows and fastlane/Fastfile in {}; for a new app, run oore init", args.dir.display())
    })?;
    let also: Vec<Source> = found
        .into_iter()
        .filter(|other| *other != imported.source)
        .collect();
    let path = args.dir.join(".oore.yaml");
    let written_to = if args.print {
        None
    } else {
        for existing in [path.clone(), args.dir.join(".oore.yml")] {
            if existing.exists() && !args.force {
                bail!(
                    "{} already exists; pass --force to replace it, or --print to compare",
                    existing.display()
                );
            }
        }
        fs::write(&path, &imported.yaml)
            .with_context(|| format!("failed to write {}", path.display()))?;
        Some(path.as_path())
    };
    let app = args.app.as_deref();
    if args.json {
        return print_json(&serde_json::json!({
            "source": imported.source.key(),
            "read": imported.read,
            "written_to": written_to,
            "yaml": imported.yaml,
            "workflows": imported.flows.iter().map(|flow| serde_json::json!({
                "name": flow.name,
                "platforms": platform_keys(flow),
                "steps": step_count(flow),
                "publishes_to": publishes(flow),
            })).collect::<Vec<_>>(),
            "todo": notes_json(&imported, NoteKind::Todo, app),
            "check": notes_json(&imported, NoteKind::Check, app),
            "dropped": notes_json(&imported, NoteKind::Dropped, app),
            "builtin": notes_json(&imported, NoteKind::Builtin, app),
            "also_found": also.iter().map(|source| source.key()).collect::<Vec<_>>(),
        }));
    }
    let report = report(&imported, written_to, &also, app);
    if args.print {
        print!("{}", imported.yaml);
        eprint!("\n{report}");
    } else {
        print!("{report}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const CODEMAGIC: &str = r#"
workflows:
  android-release:
    environment:
      android_signing: [upload]
      groups: [play]
    triggering:
      events: [tag]
    scripts:
      - name: Get packages
        script: flutter pub get
      - name: Sign
        script: echo $KEYSTORE | base64 --decode > android/app/upload.jks
      - name: Build
        script: flutter build appbundle --release --dart-define=KEY=$API_KEY
    artifacts:
      - build/**/outputs/**/*.aab
    publishing:
      google_play:
        credentials: $PLAY_KEY
        track: beta
"#;

    fn folder(file: &str, text: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "oore-import-{}-{}",
            std::process::id(),
            rand::random::<u32>()
        ));
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join(file), text).unwrap();
        dir
    }

    fn args(dir: &Path) -> ImportArgs {
        ImportArgs {
            dir: dir.to_path_buf(),
            from: None,
            app: Some("Kite".to_string()),
            force: false,
            print: false,
            json: false,
        }
    }

    #[test]
    fn a_codemagic_folder_gets_a_valid_file_and_keeps_an_existing_one() {
        let dir = folder("codemagic.yaml", CODEMAGIC);
        handle_import(args(&dir)).unwrap();
        let file = fs::read_to_string(dir.join(".oore.yaml")).unwrap();
        oore_contract::parse_repository_config(&file).unwrap();
        assert!(file.contains("track: open"));
        assert!(file.contains("API_KEY: ${{ secrets.API_KEY }}"));
        assert!(!file.contains("base64"));
        let error = handle_import(args(&dir)).unwrap_err().to_string();
        assert!(error.contains("--force"), "{error}");
        handle_import(ImportArgs {
            force: true,
            ..args(&dir)
        })
        .unwrap();
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn the_report_names_the_app_in_its_commands() {
        let dir = folder("codemagic.yaml", CODEMAGIC);
        let imported = oore_import::import(&load(&dir).unwrap(), None).unwrap();
        let report = report(&imported, None, &[Source::Github], Some("Kite"));
        assert!(
            report.contains("oore signing add --app Kite --name upload"),
            "{report}"
        );
        assert!(
            report.contains("oore secret set API_KEY --app Kite"),
            "{report}"
        );
        assert!(report.contains("--from github"), "{report}");
        assert!(!report.contains("<app>"), "{report}");
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn a_folder_without_a_setup_says_what_is_read() {
        let dir = folder("README.md", "hello");
        let error = handle_import(args(&dir)).unwrap_err().to_string();
        assert!(error.contains("codemagic.yaml"), "{error}");
        assert!(error.contains("oore init"), "{error}");
        let _ = fs::remove_dir_all(dir);
    }
}

//! `oore init`: write a starter `.oore.yaml` for the app in a folder.
//!
//! It finds the app the way the web UI's "Add pipeline" does, writes a
//! version 2 file with one target per platform, and validates it with the
//! runner's schema before saying so.

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, bail};
use clap::Args;
use oore_contract::app_starter::{self, AppFiles, AppFramework, AppStarter, DetectedApp};
use oore_contract::{BuildPlatform, parse_repository_config};

#[derive(Debug, Args)]
pub struct InitArgs {
    /// The app's repository folder.
    #[arg(default_value = ".")]
    pub dir: PathBuf,
    /// Replace an existing `.oore.yaml`.
    #[arg(long)]
    pub force: bool,
    /// Print the file instead of writing it.
    #[arg(long)]
    pub print: bool,
    /// Write instructions for coding agents instead: a marked section in
    /// AGENTS.md and a Claude Code skill in .claude/skills/oore/SKILL.md.
    /// Running it again updates them in place.
    #[arg(long)]
    pub agents: bool,
}

/// The schema line editors read to check and complete the file.
pub const SCHEMA_LINE: &str =
    "# yaml-language-server: $schema=https://docs.oore.build/schema/oore-yaml-v2.json\n";

const AGENTS_BEGIN: &str =
    "<!-- oore:begin (written by oore init --agents; edits here are replaced) -->";
const AGENTS_END: &str = "<!-- oore:end -->";

/// What coding agents need to build this app on Oore. The same text is
/// published at https://docs.oore.build/build/automate/agent-instructions.
pub const AGENT_INSTRUCTIONS: &str = include_str!("agent_instructions.md");

const SKILL_HEADER: &str = "---\nname: oore\ndescription: Build, test and ship this mobile app on Oore with the oore CLI. Use when asked to build the app, check a failed build, change .oore.yaml, or share a build with testers.\n---\n\n";

/// `existing` with the Oore section replaced, or added at the end.
pub fn merge_agents_section(existing: &str) -> String {
    let section = format!("{AGENTS_BEGIN}\n{AGENT_INSTRUCTIONS}{AGENTS_END}\n");
    if let (Some(start), Some(end)) = (existing.find(AGENTS_BEGIN), existing.find(AGENTS_END))
        && start < end
    {
        let after = &existing[end + AGENTS_END.len()..];
        let after = after.strip_prefix('\n').unwrap_or(after);
        return format!("{}{section}{after}", &existing[..start]);
    }
    if existing.trim().is_empty() {
        return section;
    }
    let separator = if existing.ends_with("\n\n") {
        ""
    } else if existing.ends_with('\n') {
        "\n"
    } else {
        "\n\n"
    };
    format!("{existing}{separator}{section}")
}

fn handle_agents(args: &InitArgs) -> anyhow::Result<()> {
    let skill = format!("{SKILL_HEADER}{AGENT_INSTRUCTIONS}");
    if args.print {
        print!("{AGENT_INSTRUCTIONS}");
        return Ok(());
    }
    let agents_path = args.dir.join("AGENTS.md");
    let existing = match fs::read_to_string(&agents_path) {
        Ok(existing) => existing,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(error) => {
            return Err(error).with_context(|| format!("failed to read {}", agents_path.display()));
        }
    };
    let merged = merge_agents_section(&existing);
    fs::write(&agents_path, &merged)
        .with_context(|| format!("failed to write {}", agents_path.display()))?;
    let skill_path = args.dir.join(".claude/skills/oore/SKILL.md");
    if let Some(parent) = skill_path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("failed to create {}", parent.display()))?;
    }
    fs::write(&skill_path, skill)
        .with_context(|| format!("failed to write {}", skill_path.display()))?;
    println!(
        "{} the Oore section in {} and wrote {}.",
        if existing.contains(AGENTS_BEGIN) {
            "Updated"
        } else {
            "Added"
        },
        agents_path.display(),
        skill_path.display()
    );
    println!("Commit both so every agent working in this repository finds them.");
    Ok(())
}

/// Files whose presence says a platform folder holds a buildable app; the
/// same markers the backend reads for app detection.
const PLATFORM_MARKERS: [(BuildPlatform, &[&str]); 3] = [
    (
        BuildPlatform::Android,
        &["android/app/build.gradle", "android/app/build.gradle.kts"],
    ),
    (
        BuildPlatform::Ios,
        &["ios/Runner/Info.plist", "ios/Podfile"],
    ),
    (
        BuildPlatform::Macos,
        &["macos/Runner/Info.plist", "macos/Podfile"],
    ),
];

fn read_pubspec(raw: &str) -> (Option<String>, bool) {
    let name = raw.lines().find_map(|line| {
        let value = line.strip_prefix("name:")?.trim();
        let value = value.trim_matches(|c| c == '"' || c == '\'');
        (!value.is_empty()).then(|| value.to_string())
    });
    let flutter = raw.lines().any(|line| {
        let line = line.trim_end();
        line == "flutter:" || line.trim_start().starts_with("sdk: flutter")
    });
    (name, flutter)
}

/// Texts of the files the shared detection reads, from a folder.
fn app_files(dir: &Path) -> AppFiles {
    let mut files = AppFiles::new();
    let read = |files: &mut AppFiles, name: &str| {
        if let Ok(text) = fs::read_to_string(dir.join(name)) {
            files.insert(name.to_string(), text);
        }
    };
    for name in app_starter::READ_FILES {
        read(&mut files, name);
    }
    for name in app_starter::gradle_module_files(&files) {
        read(&mut files, &name);
    }
    for name in app_starter::PRESENT_FILES {
        if dir.join(name).is_file() {
            files.insert(name.to_string(), String::new());
        }
    }
    files
}

fn detect_flutter(dir: &Path, name: Option<String>) -> anyhow::Result<DetectedApp> {
    let mut prepare = vec![app_starter::StarterCommand {
        name: "Get packages".to_string(),
        run: "flutter pub get".to_string(),
    }];
    if dir.join("test").is_dir() {
        prepare.push(app_starter::StarterCommand {
            name: "Tests".to_string(),
            run: "flutter test".to_string(),
        });
    }
    let starters = PLATFORM_MARKERS
        .into_iter()
        .filter(|(_, markers)| markers.iter().any(|marker| dir.join(marker).is_file()))
        .map(|(platform, _)| {
            let (build, artifacts) = match platform {
                BuildPlatform::Android => (
                    "flutter build apk --debug",
                    "build/app/outputs/flutter-apk/*.apk",
                ),
                BuildPlatform::Ios => (
                    "flutter build ipa --release --export-method ad-hoc",
                    "build/ios/ipa/*.ipa",
                ),
                BuildPlatform::Macos => (
                    "flutter build macos --release",
                    "build/macos/Build/Products/Release/*.app",
                ),
            };
            AppStarter {
                platform,
                prepare: prepare.clone(),
                build: build.to_string(),
                artifacts: vec![artifacts.to_string()],
            }
        })
        .collect::<Vec<_>>();
    if starters.is_empty() {
        bail!(
            "{} has no android/, ios/ or macos/ app folder; run flutter create --platforms=android,ios . first",
            dir.display()
        );
    }
    Ok(DetectedApp {
        name,
        framework: AppFramework::Flutter,
        starters,
    })
}

pub fn detect(dir: &Path) -> anyhow::Result<DetectedApp> {
    if let Ok(raw) = fs::read_to_string(dir.join("pubspec.yaml")) {
        let (name, flutter) = read_pubspec(&raw);
        if flutter {
            return detect_flutter(dir, name);
        }
    }
    let Some(app) = app_starter::detect(&app_files(dir)) else {
        bail!(
            "found no Flutter, React Native, Expo, Capacitor or Android app in {}. Run oore init in the folder that has the app's pubspec.yaml, package.json or settings.gradle. For any other app, write .oore.yaml by hand: https://docs.oore.build/reference/config/oore-yaml-v2",
            dir.display()
        );
    };
    if app.starters.is_empty() {
        bail!(
            "{} holds a {} app without an android/ folder, so there is nothing to build yet",
            dir.display(),
            app.framework.title()
        );
    }
    Ok(app)
}

/// Folders that hold what an app is built from or into, never another app.
const NOT_APP_FOLDERS: [&str; 6] = ["node_modules", "build", "Pods", "vendor", "dist", "out"];

/// How far below the given folder `oore init` looks for apps.
const SEARCH_DEPTH: usize = 4;

/// Folders with an app below `dir`, nearest first. It does not look inside an
/// app, whose `android` folder is a Gradle project of its own.
fn apps_below(dir: &Path) -> Vec<(PathBuf, DetectedApp)> {
    let mut found = Vec::new();
    let mut level = vec![dir.to_path_buf()];
    for _ in 0..SEARCH_DEPTH {
        let mut next = Vec::new();
        for parent in &level {
            let Ok(entries) = fs::read_dir(parent) else {
                continue;
            };
            let mut folders: Vec<PathBuf> = entries
                .flatten()
                .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
                .filter(|entry| {
                    let name = entry.file_name();
                    let name = name.to_string_lossy();
                    !name.starts_with('.') && !NOT_APP_FOLDERS.contains(&name.as_ref())
                })
                .map(|entry| entry.path())
                .collect();
            folders.sort();
            for folder in folders {
                match detect(&folder) {
                    Ok(app) => found.push((folder, app)),
                    Err(_) => next.push(folder),
                }
            }
        }
        level = next;
    }
    found
}

/// The app in `dir`, or the only one in the folders below it: a monorepo
/// keeps its app in `mobile` or `apps/mobile`, a package in `example`.
fn find_app(dir: &Path) -> anyhow::Result<(PathBuf, DetectedApp)> {
    let error = match detect(dir) {
        Ok(app) => return Ok((dir.to_path_buf(), app)),
        Err(error) => error,
    };
    let mut below = apps_below(dir);
    match below.len() {
        // Run from inside the app, such as its `lib` folder.
        0 => dir
            .ancestors()
            .skip(1)
            .take_while(|folder| {
                !folder.join(".git").exists()
                    || folder.join("pubspec.yaml").exists()
                    || folder.join("package.json").exists()
            })
            .find_map(|folder| Some((folder.to_path_buf(), detect(folder).ok()?)))
            .ok_or(error),
        1 => Ok(below.remove(0)),
        count => {
            const SHOWN: usize = 12;
            let mut list: String = below
                .iter()
                .take(SHOWN)
                .map(|(folder, app)| {
                    format!(
                        "\n  oore init {}    {} ({})",
                        folder.display(),
                        app.name.as_deref().unwrap_or("app"),
                        app.framework.title()
                    )
                })
                .collect();
            if count > SHOWN {
                list.push_str(&format!("\n  and {} more", count - SHOWN));
            }
            bail!(
                "{} holds {count} apps. Name the one this pipeline builds:{list}",
                dir.display()
            )
        }
    }
}

/// The top folder of the Git repository `dir` is in, where Oore looks for
/// `.oore.yaml`.
fn repository_root(dir: &Path) -> Option<PathBuf> {
    dir.ancestors()
        .find(|folder| folder.join(".git").exists())
        .map(Path::to_path_buf)
}

/// A Flutter version the repository names, and the file that names it.
#[derive(Debug, PartialEq, Eq)]
pub struct NamedFlutter {
    pub version: String,
    pub from: String,
}

/// `text` when it is a Flutter release such as `3.24.5`, without FVM's
/// channel (`3.24.5@beta`) and asdf's (`3.24.5-stable`).
fn flutter_release(text: &str) -> Option<String> {
    let text = text
        .trim()
        .trim_matches(['"', '\''])
        .trim_start_matches('v');
    let release = text.split(['@', '-']).next()?;
    let numbers: Vec<&str> = release.split('.').collect();
    let is_release = numbers.len() == 3
        && numbers
            .iter()
            .all(|part| !part.is_empty() && part.chars().all(|c| c.is_ascii_digit()));
    is_release.then(|| release.to_string())
}

/// The value of `key:` on a line, as CI files and pubspecs write it.
fn line_value<'a>(line: &'a str, key: &str) -> Option<&'a str> {
    let value = line
        .trim()
        .strip_prefix(key)?
        .trim_start()
        .strip_prefix(':')?;
    Some(value.split(" #").next().unwrap_or(value).trim())
}

/// The Flutter version the app is built with, where its repository says so:
/// FVM's files, asdf's `.tool-versions`, the app's own CI, or an exact
/// `environment: flutter:` in the pubspec. Few apps have the `.fvmrc` at the
/// top of the repository that Oore reads by itself, and without a version a
/// runner builds with its newest Flutter, which an app that is a few months
/// old often does not build with.
pub fn named_flutter(app_dir: &Path, root: &Path) -> Option<NamedFlutter> {
    let shown = |path: &Path| {
        path.strip_prefix(root)
            .unwrap_or(path)
            .display()
            .to_string()
    };
    let named = |path: PathBuf, version: Option<String>| {
        version.map(|version| NamedFlutter {
            version,
            from: shown(&path),
        })
    };
    let mut folders = vec![app_dir];
    if root != app_dir {
        folders.push(root);
    }
    for folder in folders {
        let path = folder.join(".fvmrc");
        if let Ok(text) = fs::read_to_string(&path) {
            // Oore reads this one by itself.
            if folder == root {
                return None;
            }
            let version = serde_json::from_str::<serde_json::Value>(&text)
                .ok()
                .and_then(|json| flutter_release(json.get("flutter")?.as_str()?));
            if version.is_some() {
                return named(path, version);
            }
        }
        let path = folder.join(".fvm/fvm_config.json");
        if let Ok(text) = fs::read_to_string(&path) {
            let version = serde_json::from_str::<serde_json::Value>(&text)
                .ok()
                .and_then(|json| flutter_release(json.get("flutterSdkVersion")?.as_str()?));
            if version.is_some() {
                return named(path, version);
            }
        }
        let path = folder.join(".tool-versions");
        if let Ok(text) = fs::read_to_string(&path) {
            let version = text
                .lines()
                .find_map(|line| flutter_release(line.trim().strip_prefix("flutter ")?));
            if version.is_some() {
                return named(path, version);
            }
        }
    }
    // What the app's own CI installs, as `subosito/flutter-action` takes it.
    let mut workflows: Vec<PathBuf> = fs::read_dir(root.join(".github/workflows"))
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            matches!(
                path.extension().and_then(|e| e.to_str()),
                Some("yml" | "yaml")
            )
        })
        .collect();
    workflows.sort();
    let newest = workflows
        .into_iter()
        .filter_map(|path| {
            let text = fs::read_to_string(&path).ok()?;
            let version = text
                .lines()
                .filter_map(|line| flutter_release(line_value(line, "flutter-version")?))
                .max_by_key(|version| version_key(version))?;
            Some((version, path))
        })
        .max_by_key(|(version, _)| version_key(version));
    if let Some((version, path)) = newest {
        return named(path, Some(version));
    }
    let path = app_dir.join("pubspec.yaml");
    let pubspec: serde_yaml::Value = serde_yaml::from_str(&fs::read_to_string(&path).ok()?).ok()?;
    let exact = pubspec.get("environment")?.get("flutter")?.as_str()?;
    named(path, flutter_release(exact.trim().trim_start_matches("==")))
}

fn version_key(version: &str) -> Vec<u32> {
    version
        .split('.')
        .map(|part| part.parse().unwrap_or(0))
        .collect()
}

/// What the file says about a target, above its build command.
fn target_comment(framework: AppFramework, platform: &BuildPlatform) -> &'static str {
    match (platform, framework) {
        (BuildPlatform::Ios, _) => {
            "    # An ad hoc IPA for registered iPhones. Turn on iOS signing for the\n\
             \x20   # pipeline in Oore before the first iOS build.\n"
        }
        (BuildPlatform::Macos, _) => "",
        (BuildPlatform::Android, AppFramework::ReactNative | AppFramework::Expo) => {
            "    # A release APK, because a debug one has no JavaScript in it. Until this\n\
             \x20   # file names a keystore under signing, it has the project's own signing.\n"
        }
        (BuildPlatform::Android, _) => {
            "    # A debug APK anyone on the team can install. No signing needed.\n"
        }
    }
}

/// The starter file, with the Flutter version the repository names. A
/// command in `tests_off` is written as a comment where the tests would run.
pub fn starter_file_with(
    app: &DetectedApp,
    flutter: Option<&NamedFlutter>,
    tests_off: Option<&str>,
) -> String {
    let mut out = String::from(SCHEMA_LINE);
    out.push_str(&format!(
        "# Oore pipeline for {}, written by oore init.\n",
        app.name
            .as_deref()
            .unwrap_or("this app")
            .replace(char::is_control, " ")
    ));
    out.push_str(
        "# Oore reads this file from the commit it builds, so changes ride with the code.\n\
         # Reference: https://docs.oore.build/reference/config/oore-yaml-v2\n\
         version: 2\n\n",
    );
    if let Some(flutter) = flutter {
        out.push_str(&format!(
            "app:\n  # The version {} names. Runners build with this Flutter.\n  flutter: '{}'\n\n",
            flutter.from, flutter.version
        ));
    }
    out.push_str("targets:\n");
    for starter in &app.starters {
        out.push_str(&format!(
            "  {}:\n{}    build: {}\n    artifacts: [{}]\n",
            starter.platform.as_str(),
            target_comment(app.framework, &starter.platform),
            starter.build,
            starter.artifacts.join(", ")
        ));
    }
    // Every target of an app prepares the same way.
    let prepare = app
        .starters
        .first()
        .map_or(&[][..], |starter| &starter.prepare);
    if !prepare.is_empty() {
        out.push_str("\nsteps:\n");
        for command in prepare {
            out.push_str(&format!(
                "  - name: {}\n    run: {}\n",
                command.name, command.run
            ));
        }
        if let Some(run) = tests_off {
            out.push_str(&format!(
                "  # The app's own CI does not run its tests, so the first build does not\n\
                 \x20 # either. Take the # away to run them before every build.\n\
                 \x20 # - name: Tests\n  #   run: {run}\n"
            ));
        }
        out.push_str("  - build\n");
    }
    out
}

/// Files in which an app's CI says what it runs.
const CI_FILES: [&str; 5] = [
    ".gitlab-ci.yml",
    "codemagic.yaml",
    "bitrise.yml",
    ".circleci/config.yml",
    "azure-pipelines.yml",
];

/// Whether the repository's own CI runs `flutter test`. Tests nobody runs
/// are often the counter test `flutter create` wrote, which fails as soon as
/// the app has a screen of its own.
fn ci_runs_tests(root: &Path) -> bool {
    let workflows = fs::read_dir(root.join(".github/workflows"))
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.path());
    CI_FILES
        .iter()
        .map(|file| root.join(file))
        .chain(workflows)
        .filter_map(|path| fs::read_to_string(path).ok())
        .any(|text| text.contains("flutter test") || text.contains("very_good test"))
}

/// Whether the app uses build_runner and a file it generates is not in the
/// repository: a `part 'x.g.dart'` (or `.freezed.dart` and the like) under
/// `lib` whose file is missing.
fn leaves_out_generated_code(app_dir: &Path) -> bool {
    let uses_build_runner = fs::read_to_string(app_dir.join("pubspec.yaml")).is_ok_and(|text| {
        text.lines()
            .any(|line| line.trim_start().starts_with("build_runner:"))
    });
    if !uses_build_runner {
        return false;
    }
    let mut folders = vec![app_dir.join("lib")];
    let mut seen = 0;
    while let Some(folder) = folders.pop() {
        for entry in fs::read_dir(&folder).into_iter().flatten().flatten() {
            let path = entry.path();
            if path.is_dir() {
                folders.push(path);
                continue;
            }
            if path.extension().is_none_or(|extension| extension != "dart") {
                continue;
            }
            seen += 1;
            if seen > MAX_DART_FILES_READ {
                return false;
            }
            let Ok(text) = fs::read_to_string(&path) else {
                continue;
            };
            let missing = text
                .lines()
                .filter_map(|line| line.trim().strip_prefix("part '")?.strip_suffix("';"))
                // `a.g.dart`: a second extension marks a generated file.
                .filter(|part| part.trim_end_matches(".dart").contains('.'))
                .any(|part| !folder.join(part).exists());
            if missing {
                return true;
            }
        }
    }
    false
}

/// Enough for any app, and a bound on what `oore init` reads.
const MAX_DART_FILES_READ: usize = 20_000;

fn platform_names(platforms: &[BuildPlatform]) -> String {
    let names = platforms
        .iter()
        .map(oore_contract::pipeline_config::platform_title)
        .collect::<Vec<_>>();
    match names.as_slice() {
        [] => String::new(),
        [one] => (*one).to_string(),
        [rest @ .., last] => format!("{} and {last}", rest.join(", ")),
    }
}

pub fn handle_init(args: InitArgs) -> anyhow::Result<()> {
    if args.agents {
        return handle_agents(&args);
    }
    let dir = fs::canonicalize(&args.dir).unwrap_or_else(|_| args.dir.clone());
    let (app_dir, mut app) = find_app(&dir)?;
    // Oore reads the file at the top of the repository and runs every step
    // there, so an app further down gets commands that go to its folder.
    let root = repository_root(&app_dir).unwrap_or_else(|| dir.clone());
    let folder = app_dir
        .strip_prefix(&root)
        .ok()
        .and_then(Path::to_str)
        .unwrap_or_default()
        .to_string();
    // Code the repository leaves out has to be made before the app compiles.
    let generates = app.framework == AppFramework::Flutter && leaves_out_generated_code(&app_dir);
    if generates {
        for starter in &mut app.starters {
            let after_packages = starter.prepare.len().min(1);
            starter.prepare.insert(
                after_packages,
                app_starter::StarterCommand {
                    name: "Generate code".to_string(),
                    run: "dart run build_runner build --delete-conflicting-outputs".to_string(),
                },
            );
        }
    }
    // The packages of a JavaScript monorepo belong to the folder with the
    // lock file, often the top one.
    let own_files = app_files(&app_dir);
    let workspace = app
        .is_unlocked(&own_files)
        .then(|| {
            app_starter::folders_above(&folder).find_map(|above| {
                let files = app_files(&root.join(above));
                app_starter::LOCK_FILES
                    .iter()
                    .any(|name| files.contains_key(*name))
                    .then_some((above, files))
            })
        })
        .flatten();
    app = app.in_folder(
        &folder,
        workspace.as_ref().map(|(above, files)| (*above, files)),
    );
    let platforms = app
        .starters
        .iter()
        .map(|starter| starter.platform.clone())
        .collect::<Vec<_>>();
    let flutter = (app.framework == AppFramework::Flutter)
        .then(|| named_flutter(&app_dir, &root))
        .flatten();
    // Tests the app's own CI does not run would likely fail the first build.
    let mut tests_off = None;
    if app.framework == AppFramework::Flutter && !ci_runs_tests(&root) {
        for starter in &mut app.starters {
            if let Some(at) = starter.prepare.iter().position(|c| c.name == "Tests") {
                tests_off = Some(starter.prepare.remove(at).run);
            }
        }
    }
    let file = starter_file_with(&app, flutter.as_ref(), tests_off.as_deref());
    // The runner's schema has the last word, so a bad template never lands.
    parse_repository_config(&file)
        .map_err(|error| anyhow::anyhow!("the starter file is invalid: {error}"))?;
    if args.print {
        print!("{file}");
        return Ok(());
    }
    let path = root.join(".oore.yaml");
    for existing in [path.clone(), root.join(".oore.yml")] {
        if existing.exists() && !args.force {
            bail!(
                "{} already exists; pass --force to replace it, or --print to compare",
                existing.display()
            );
        }
    }
    fs::write(&path, &file).with_context(|| format!("failed to write {}", path.display()))?;
    let place = if folder.is_empty() {
        String::new()
    } else {
        format!(" in {folder}")
    };
    println!(
        "Wrote {} for {}{place} ({}, {}). It is valid.",
        path.display(),
        app.name.as_deref().unwrap_or("the app"),
        app.framework.title(),
        platform_names(&platforms)
    );
    if let Some(flutter) = &flutter {
        println!(
            "It builds with Flutter {}, the version {} names.",
            flutter.version, flutter.from
        );
    }
    if generates {
        println!(
            "It runs build_runner before the build, because the repository leaves out the code it generates."
        );
    }
    if tests_off.is_some() {
        println!(
            "It does not run the tests, because the app's own CI does not. The file says how to turn them on."
        );
    }
    if !folder.is_empty() {
        println!(
            "The file is at the top of the repository, where Oore looks for it. Its commands start with `cd {folder}`."
        );
    }
    println!(
        "Next: commit and push it, then run `oore app add` here or add the app in the web app. Oore finds the file and builds from it."
    );
    if platforms.contains(&BuildPlatform::Ios) {
        println!("iOS builds need signing: add a certificate and profiles to the pipeline first.");
    } else if app.framework != AppFramework::Flutter && app_dir.join("ios").is_dir() {
        println!(
            "It has no iOS target: oore init writes one for Flutter apps only. Add your own command under targets.ios."
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn app_dir(files: &[&str]) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "oore-init-{}-{}",
            std::process::id(),
            rand::random::<u32>()
        ));
        fs::create_dir_all(&dir).unwrap();
        for file in files {
            let path = dir.join(file);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, "").unwrap();
        }
        fs::write(
            dir.join("pubspec.yaml"),
            "name: coin\ndependencies:\n  flutter:\n    sdk: flutter\n",
        )
        .unwrap();
        dir
    }

    #[test]
    fn a_flutter_app_gets_a_valid_file_per_platform() {
        let dir = app_dir(&["android/app/build.gradle.kts", "ios/Podfile", "test/a.dart"]);
        let app = detect(&dir).unwrap();
        assert_eq!(app.name.as_deref(), Some("coin"));
        assert_eq!(app.starters.len(), 2);
        let file = starter_file_with(&app, None, None);
        let config = parse_repository_config(&file).unwrap();
        assert_eq!(config.version(), 2);
        assert!(file.contains("flutter build apk --debug"));
        assert!(file.contains("run: flutter test"));
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn init_does_not_replace_a_file_without_force() {
        let dir = app_dir(&["android/app/build.gradle"]);
        handle_init(InitArgs {
            dir: dir.clone(),
            force: false,
            print: false,
            agents: false,
        })
        .unwrap();
        assert!(
            !fs::read_to_string(dir.join(".oore.yaml"))
                .unwrap()
                .contains("Tests")
        );
        assert!(
            handle_init(InitArgs {
                dir: dir.clone(),
                force: false,
                print: false,
                agents: false,
            })
            .is_err()
        );
        handle_init(InitArgs {
            dir: dir.clone(),
            force: true,
            print: false,
            agents: false,
        })
        .unwrap();
        let _ = fs::remove_dir_all(dir);
    }

    fn init(dir: &Path) -> anyhow::Result<()> {
        handle_init(InitArgs {
            dir: dir.to_path_buf(),
            force: false,
            print: false,
            agents: false,
        })
    }

    /// A package repository: no app at the top, one in `example`.
    fn package_repository() -> PathBuf {
        let root = app_dir(&[".git/HEAD", "lib/coin.dart"]);
        for file in ["example/android/app/build.gradle", "example/lib/main.dart"] {
            let path = root.join(file);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, "").unwrap();
        }
        fs::write(
            root.join("example/pubspec.yaml"),
            "name: coin_example\ndependencies:\n  flutter:\n    sdk: flutter\n",
        )
        .unwrap();
        root
    }

    #[test]
    fn an_app_in_a_subfolder_gets_its_file_at_the_top_of_the_repository() {
        for start in ["", "example", "example/lib"] {
            let root = package_repository();
            init(&root.join(start)).unwrap();
            assert!(!root.join("example/.oore.yaml").exists());
            let file = fs::read_to_string(root.join(".oore.yaml")).unwrap();
            assert!(
                file.contains("run: cd example && flutter pub get"),
                "{file}"
            );
            assert!(file.contains("build: cd example && flutter build apk --debug"));
            assert!(file.contains("artifacts: [example/build/app/outputs/flutter-apk/*.apk]"));
            parse_repository_config(&file).unwrap();
            let _ = fs::remove_dir_all(root);
        }
    }

    #[test]
    fn the_flutter_version_comes_from_where_the_repository_names_it() {
        let write = |root: &Path, file: &str, text: &str| {
            let path = root.join(file);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, text).unwrap();
        };
        let named = |root: &Path| {
            named_flutter(&root.join("example"), root).map(|named| (named.version, named.from))
        };
        let pin = |version: &str, from: &str| Some((version.to_string(), from.to_string()));

        let root = package_repository();
        assert_eq!(named(&root), None);
        write(
            &root,
            "example/pubspec.yaml",
            "name: a\nenvironment:\n  sdk: ^3.5.0\n  flutter: 3.24.3\ndependencies:\n  flutter:\n    sdk: flutter\n",
        );
        assert_eq!(named(&root), pin("3.24.3", "example/pubspec.yaml"));
        // A range is not a version.
        write(
            &root,
            "example/pubspec.yaml",
            "name: a\nenvironment:\n  flutter: '>=3.24.0'\ndependencies:\n  flutter:\n    sdk: flutter\n",
        );
        assert_eq!(named(&root), None);
        write(
            &root,
            ".github/workflows/ci.yml",
            "steps:\n  - uses: subosito/flutter-action@v2\n    with:\n      flutter-version: '3.22.2' # pinned\n      channel: stable\n",
        );
        write(
            &root,
            ".github/workflows/web.yaml",
            "with:\n  flutter-version: 3.19.0\n",
        );
        write(
            &root,
            ".github/workflows/x.yml",
            "with:\n  flutter-version: ${{ matrix.flutter }}\n",
        );
        assert_eq!(named(&root), pin("3.22.2", ".github/workflows/ci.yml"));
        write(&root, ".tool-versions", "java 17\nflutter 3.27.1-stable\n");
        assert_eq!(named(&root), pin("3.27.1", ".tool-versions"));
        write(
            &root,
            ".fvm/fvm_config.json",
            r#"{"flutterSdkVersion": "3.10.6"}"#,
        );
        assert_eq!(named(&root), pin("3.10.6", ".fvm/fvm_config.json"));
        write(&root, "example/.fvmrc", r#"{"flutter": "3.29.0@beta"}"#);
        assert_eq!(named(&root), pin("3.29.0", "example/.fvmrc"));

        init(&root).unwrap();
        let file = fs::read_to_string(root.join(".oore.yaml")).unwrap();
        assert!(
            file.contains("app:\n  # The version example/.fvmrc names."),
            "{file}"
        );
        assert!(file.contains("  flutter: '3.29.0'\n\ntargets:"));
        let config = parse_repository_config(&file).unwrap();
        let plan = config
            .plan(oore_contract::PlanRequest {
                workflow: None,
                selected_platforms: None,
                build_play_bundle: false,
            })
            .unwrap();
        assert_eq!(plan.flutter_version.as_deref(), Some("3.29.0"));

        // Oore reads a .fvmrc at the top by itself.
        write(&root, ".fvmrc", r#"{"flutter": "3.32.0"}"#);
        assert_eq!(named(&root), pin("3.29.0", "example/.fvmrc"));
        fs::remove_file(root.join("example/.fvmrc")).unwrap();
        assert_eq!(named(&root), None);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn code_the_repository_leaves_out_is_a_reason_to_run_build_runner() {
        // As harpy and lichess: `part 'x.freezed.dart'` with no such file.
        let dir = app_dir(&["lib/model.dart", "lib/model.g.dart", "lib/src/user.dart"]);
        fs::write(
            dir.join("pubspec.yaml"),
            "name: a\ndev_dependencies:\n  build_runner: ^2.4.0\n",
        )
        .unwrap();
        fs::write(dir.join("lib/model.dart"), "part 'model.g.dart';\n").unwrap();
        fs::write(dir.join("lib/src/user.dart"), "part 'user_view.dart';\n").unwrap();
        fs::write(dir.join("lib/src/user_view.dart"), "part of 'user.dart';\n").unwrap();
        assert!(!leaves_out_generated_code(&dir));

        fs::write(
            dir.join("lib/src/user.dart"),
            "import 'a.dart';\n\npart 'user.freezed.dart';\n",
        )
        .unwrap();
        assert!(leaves_out_generated_code(&dir));

        fs::write(dir.join("pubspec.yaml"), "name: a\n").unwrap();
        assert!(!leaves_out_generated_code(&dir));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn tests_run_in_the_first_build_only_when_the_apps_ci_runs_them() {
        let dir = app_dir(&[
            ".git/HEAD",
            "android/app/build.gradle",
            "test/widget_test.dart",
        ]);
        init(&dir).unwrap();
        let file = fs::read_to_string(dir.join(".oore.yaml")).unwrap();
        assert!(
            file.contains("  # - name: Tests\n  #   run: flutter test\n  - build\n"),
            "{file}"
        );
        assert!(!file.contains("\n  - name: Tests"));
        parse_repository_config(&file).unwrap();

        fs::create_dir_all(dir.join(".github/workflows")).unwrap();
        fs::write(
            dir.join(".github/workflows/ci.yml"),
            "run: flutter test --coverage\n",
        )
        .unwrap();
        fs::remove_file(dir.join(".oore.yaml")).unwrap();
        init(&dir).unwrap();
        let file = fs::read_to_string(dir.join(".oore.yaml")).unwrap();
        assert!(
            file.contains("\n  - name: Tests\n    run: flutter test\n  - build\n"),
            "{file}"
        );
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn several_apps_are_listed_instead_of_guessed() {
        let root = package_repository();
        let second = root.join("apps/admin");
        fs::create_dir_all(second.join("android/app")).unwrap();
        fs::write(second.join("android/app/build.gradle.kts"), "").unwrap();
        fs::copy(
            root.join("example/pubspec.yaml"),
            second.join("pubspec.yaml"),
        )
        .unwrap();
        let error = init(&root).unwrap_err().to_string();
        assert!(error.contains("holds 2 apps"), "{error}");
        assert!(error.contains("apps/admin") && error.contains("example"));
        assert!(!root.join(".oore.yaml").exists());
        init(&second).unwrap();
        let file = fs::read_to_string(root.join(".oore.yaml")).unwrap();
        assert!(file.contains("cd apps/admin && flutter build apk --debug"));
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn the_starter_file_names_its_schema_first() {
        let dir = app_dir(&["android/app/build.gradle"]);
        let file = starter_file_with(&detect(&dir).unwrap(), None, None);
        assert!(file.starts_with(SCHEMA_LINE));
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn the_agents_section_is_added_once_and_updated_in_place() {
        let added = merge_agents_section("# My app\n\nRun tests first.\n");
        assert!(added.starts_with("# My app\n\nRun tests first.\n\n<!-- oore:begin"));
        assert_eq!(merge_agents_section(&added), added);
        let stale = added.replace("oore build why", "old text");
        let edited = format!("{stale}\n## Mine\n");
        let updated = merge_agents_section(&edited);
        assert_eq!(updated.matches(AGENTS_BEGIN).count(), 1);
        assert!(updated.contains("oore build why"));
        assert!(updated.ends_with("\n## Mine\n"));
        assert!(merge_agents_section("").starts_with(AGENTS_BEGIN));
    }

    #[test]
    fn init_agents_writes_agents_md_and_the_skill() {
        let dir = app_dir(&[]);
        fs::write(dir.join("AGENTS.md"), "# Rules\n").unwrap();
        let args = || InitArgs {
            dir: dir.clone(),
            force: false,
            print: false,
            agents: true,
        };
        handle_init(args()).unwrap();
        handle_init(args()).unwrap();
        let agents = fs::read_to_string(dir.join("AGENTS.md")).unwrap();
        assert!(agents.starts_with("# Rules\n"));
        assert_eq!(agents.matches(AGENTS_BEGIN).count(), 1);
        let skill = fs::read_to_string(dir.join(".claude/skills/oore/SKILL.md")).unwrap();
        assert!(skill.starts_with("---\nname: oore\n"));
        assert!(!dir.join(".oore.yaml").exists());
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn a_folder_without_an_app_is_refused() {
        let dir = app_dir(&[]);
        fs::write(dir.join("pubspec.yaml"), "name: tool\n").unwrap();
        let error = detect(&dir).unwrap_err().to_string();
        assert!(error.contains("found no Flutter, React Native"), "{error}");
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn other_frameworks_get_a_valid_file() {
        let expo = app_dir(&["yarn.lock"]);
        fs::remove_file(expo.join("pubspec.yaml")).unwrap();
        fs::write(
            expo.join("package.json"),
            r#"{"name":"@acme/hello","scripts":{"test":"jest"},"dependencies":{"expo":"~58.0.0"}}"#,
        )
        .unwrap();
        let native = app_dir(&["app/x"]);
        fs::remove_file(native.join("pubspec.yaml")).unwrap();
        fs::write(native.join("settings.gradle.kts"), "include(\":app\")\n").unwrap();
        fs::write(
            native.join("app/build.gradle.kts"),
            "plugins { id(\"com.android.application\") }\n",
        )
        .unwrap();
        for (dir, command, steps) in [
            (expo, "npx expo prebuild --platform android", true),
            (native, "./gradlew :app:assembleDebug", false),
        ] {
            let file = starter_file_with(&detect(&dir).unwrap(), None, None);
            assert_eq!(parse_repository_config(&file).unwrap().version(), 2);
            assert!(file.contains(command), "{file}");
            assert_eq!(file.contains("steps:"), steps);
            let _ = fs::remove_dir_all(dir);
        }
    }
}

//! `oore init`: write a starter `.oore.yaml` for the app in a folder.
//!
//! It finds the app the way the web UI's "Add pipeline" does, writes a
//! version 2 file with one target per platform, and validates it with the
//! runner's schema before saying so.

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, bail};
use clap::Args;
use oore_contract::app_starter::{self, AppFiles, AppFramework, AppStarter};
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

/// What `oore init` found in the folder.
#[derive(Debug, PartialEq, Eq)]
pub struct DetectedApp {
    pub name: Option<String>,
    pub framework: AppFramework,
    /// One target each, in order.
    pub starters: Vec<AppStarter>,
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
    Ok(DetectedApp {
        name: app.name,
        framework: app.framework,
        starters: app.starters,
    })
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

/// The starter file for what `detect` found.
pub fn starter_file(app: &DetectedApp) -> String {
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
         version: 2\n\ntargets:\n",
    );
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
        out.push_str("  - build\n");
    }
    out
}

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
    app.starters = app
        .starters
        .into_iter()
        .map(|starter| starter.in_folder(&folder))
        .collect();
    let platforms = app
        .starters
        .iter()
        .map(|starter| starter.platform.clone())
        .collect::<Vec<_>>();
    let file = starter_file(&app);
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
    if !folder.is_empty() {
        println!(
            "The file is at the top of the repository, where Oore looks for it. Its commands start with `cd {folder}`."
        );
    }
    println!(
        "Next: commit and push it, then add the app in Oore. Oore finds the file and builds from it."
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
        let file = starter_file(&app);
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
        let file = starter_file(&detect(&dir).unwrap());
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
            let file = starter_file(&detect(&dir).unwrap());
            assert_eq!(parse_repository_config(&file).unwrap().version(), 2);
            assert!(file.contains(command), "{file}");
            assert_eq!(file.contains("steps:"), steps);
            let _ = fs::remove_dir_all(dir);
        }
    }
}

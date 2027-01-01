//! What kind of app a repository holds, from the names and text of a few
//! files, and the first pipeline Oore proposes for it. `oore init` reads them
//! from a folder and the daemon from the source provider.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
#[cfg(feature = "openapi")]
use utoipa::ToSchema;

use crate::BuildPlatform;

/// What an app is built with, as far as its build commands differ.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[cfg_attr(feature = "openapi", derive(ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum AppFramework {
    Flutter,
    ReactNative,
    Expo,
    Capacitor,
    /// A Gradle project at the root: a native Android app, or a Kotlin
    /// Multiplatform one.
    Android,
}

impl AppFramework {
    pub fn title(self) -> &'static str {
        match self {
            AppFramework::Flutter => "Flutter",
            AppFramework::ReactNative => "React Native",
            AppFramework::Expo => "Expo",
            AppFramework::Capacitor => "Capacitor",
            AppFramework::Android => "native app",
        }
    }
}

/// A command with the name logs and checks show.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[cfg_attr(feature = "openapi", derive(ToSchema))]
pub struct StarterCommand {
    pub name: String,
    pub run: String,
}

/// A first build that needs no signing.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[cfg_attr(feature = "openapi", derive(ToSchema))]
pub struct AppStarter {
    pub platform: BuildPlatform,
    /// Commands that run before the build, in order.
    pub prepare: Vec<StarterCommand>,
    /// The command that builds the app.
    pub build: String,
    /// The files the build leaves, as artifact patterns.
    pub artifacts: Vec<String>,
}

/// Files whose presence says a platform folder of a Flutter app can be built.
pub const FLUTTER_MARKERS: [(BuildPlatform, &[&str]); 3] = [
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

/// The app name and whether `pubspec.yaml` depends on Flutter.
pub fn read_pubspec(raw: &str) -> (Option<String>, bool) {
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

/// `folder` as a shell word.
fn shell_word(folder: &str) -> String {
    let plain = folder
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || "/_-.".contains(c));
    if plain {
        folder.to_string()
    } else {
        format!("'{}'", folder.replace('\'', "'\\''"))
    }
}

impl AppStarter {
    /// The same build for an app that lives in `folder` of its repository, as
    /// in a monorepo or a package with an `example`: every command starts in
    /// that folder, and the artifact patterns count from the repository root,
    /// where Oore runs steps and collects files.
    pub fn in_folder(mut self, folder: &str) -> Self {
        let folder = folder.trim_matches('/');
        if folder.is_empty() || folder == "." {
            return self;
        }
        let enter = format!("cd {} && ", shell_word(folder));
        for command in &mut self.prepare {
            command.run.insert_str(0, &enter);
        }
        self.build.insert_str(0, &enter);
        for pattern in &mut self.artifacts {
            pattern.insert_str(0, &format!("{folder}/"));
        }
        self
    }
}

/// The command name [`DetectedApp::in_folder`] looks for.
const INSTALL_PACKAGES: &str = "Install packages";

/// Lock files of the JavaScript package managers.
pub const LOCK_FILES: [&str; 6] = [
    "package-lock.json",
    "npm-shrinkwrap.json",
    "yarn.lock",
    "pnpm-lock.yaml",
    "bun.lock",
    "bun.lockb",
];

/// The folders above `folder`, nearest first, down to the repository's own,
/// which is the empty path.
pub fn folders_above(folder: &str) -> impl Iterator<Item = &str> {
    std::iter::successors(Some(folder.trim_matches('/')), |folder| {
        (!folder.is_empty()).then(|| folder.rsplit_once('/').map_or("", |(above, _)| above))
    })
    .skip(1)
}

/// Texts of repository files by path. A file that is there but was not read,
/// such as a lock file, has an empty text.
pub type AppFiles = BTreeMap<String, String>;

/// Files whose text [`detect`] reads.
pub const READ_FILES: [&str; 3] = ["package.json", "settings.gradle.kts", "settings.gradle"];

/// Files whose presence is enough, for an app with a `package.json`.
pub const PRESENT_FILES: [&str; 9] = [
    "package-lock.json",
    "npm-shrinkwrap.json",
    "yarn.lock",
    "pnpm-lock.yaml",
    "bun.lock",
    "bun.lockb",
    "android/gradlew",
    "android/app/build.gradle",
    "android/app/build.gradle.kts",
];

/// Modules of a Gradle build whose build file is worth reading. Real builds
/// have hundreds; the app is almost always `app` or named after it.
const MAX_GRADLE_MODULES: usize = 12;

/// An app that is not a Flutter one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DetectedApp {
    pub framework: AppFramework,
    pub name: Option<String>,
    pub starters: Vec<AppStarter>,
}

impl DetectedApp {
    /// Whether the app is a JavaScript one with no lock file of its own. In
    /// a monorepo that file, and so the packages of every app, belong to a
    /// folder above.
    pub fn is_unlocked(&self, files: &AppFiles) -> bool {
        files.contains_key("package.json")
            && !LOCK_FILES.iter().any(|name| files.contains_key(*name))
    }

    /// The same app in `folder` of its repository. `workspace` is the nearest
    /// folder above with a lock file and its files, for an app that
    /// [has none](Self::is_unlocked).
    pub fn in_folder(mut self, folder: &str, workspace: Option<(&str, &AppFiles)>) -> Self {
        self.starters = self
            .starters
            .into_iter()
            .map(|starter| starter.in_folder(folder))
            .collect();
        let Some((above, files)) = workspace else {
            return self;
        };
        let package = files
            .get("package.json")
            .and_then(|text| serde_json::from_str(text).ok())
            .unwrap_or_default();
        let install = install_command(files, &package);
        for command in self
            .starters
            .iter_mut()
            .flat_map(|starter| &mut starter.prepare)
            .filter(|command| command.name == INSTALL_PACKAGES)
        {
            command.run = if above.is_empty() {
                install.to_string()
            } else {
                format!("cd {} && {install}", shell_word(above))
            };
        }
        self
    }
}

/// The build files of the Gradle modules in `files`' settings, which
/// [`detect`] needs to tell the app from its libraries.
pub fn gradle_module_files(files: &AppFiles) -> Vec<String> {
    let Some(settings) = gradle_settings(files) else {
        return Vec::new();
    };
    let mut modules = gradle_modules(settings);
    // The likeliest names first, so a cut list still has the app.
    modules.sort_by_key(|module| {
        let name = module.rsplit('/').next().unwrap_or(module).to_lowercase();
        match name.as_str() {
            "app" => 0,
            "androidapp" | "android" | "composeapp" => 1,
            name if name.contains("app") => 2,
            _ => 3,
        }
    });
    modules.truncate(MAX_GRADLE_MODULES);
    modules
        .iter()
        .flat_map(|module| {
            [
                format!("{module}/build.gradle.kts"),
                format!("{module}/build.gradle"),
            ]
        })
        .collect()
}

fn gradle_settings(files: &AppFiles) -> Option<&str> {
    ["settings.gradle.kts", "settings.gradle"]
        .iter()
        .find_map(|name| files.get(*name))
        .map(String::as_str)
}

fn quoted(text: &str) -> impl Iterator<Item = &str> {
    text.split(['"', '\'']).skip(1).step_by(2)
}

fn without_comment(line: &str) -> &str {
    line.trim_start()
        .split_once("//")
        .filter(|(before, _)| before.is_empty() || before.ends_with(' '))
        .map_or(line, |(before, _)| before)
}

/// The folders of the modules a settings file includes: `include(":app")`,
/// `include ':app', ':core:ui'`, also over several lines.
fn gradle_modules(settings: &str) -> Vec<String> {
    let mut modules = Vec::new();
    let mut in_include = false;
    let mut in_brackets = false;
    for line in settings.lines().map(without_comment) {
        let line = line.trim();
        let starts = line
            .strip_prefix("include")
            .is_some_and(|rest| rest.starts_with(['(', ' ', '"', '\'']));
        if !starts && !in_include {
            continue;
        }
        for module in quoted(line) {
            let folder = module.trim_start_matches(':').replace(':', "/");
            let plain = !folder.is_empty()
                && !folder.contains("..")
                && !folder.starts_with('/')
                && folder
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || "/_-.".contains(c));
            if plain && !modules.contains(&folder) {
                modules.push(folder);
            }
        }
        // `include(` ends at its bracket, `include ':a',` after its commas.
        in_brackets = line.contains('(') || (in_include && in_brackets);
        in_include = if in_brackets {
            !line.contains(')')
        } else {
            line.ends_with(',')
        };
    }
    modules
}

/// Whether a module's build file makes an app and not a library. The plugin
/// can hide behind any alias, but only an app has an application ID.
fn builds_an_app(build_file: &str) -> bool {
    build_file.lines().map(without_comment).any(|line| {
        let alias = line.to_lowercase().replace(['.', '-', '_'], "");
        !line.contains("apply false")
            && (line.contains("com.android.application")
                || (line.contains("applicationId") && !line.contains("applicationIdSuffix"))
                || (alias.contains("alias(libsplugins") && alias.contains("androidapplication")))
    })
}

/// How a JavaScript app installs its packages, with its lock file respected.
fn install_command(files: &AppFiles, package: &serde_json::Value) -> &'static str {
    let has = |name: &str| files.contains_key(name);
    if has("pnpm-lock.yaml") {
        "pnpm install --frozen-lockfile"
    } else if has("yarn.lock") {
        let classic = package
            .get("packageManager")
            .and_then(serde_json::Value::as_str)
            .is_none_or(|manager| manager.starts_with("yarn@1."));
        if classic {
            "yarn install --frozen-lockfile"
        } else {
            "yarn install --immutable"
        }
    } else if has("bun.lock") || has("bun.lockb") {
        "bun install --frozen-lockfile"
    } else if has("package-lock.json") || has("npm-shrinkwrap.json") {
        "npm ci"
    } else {
        "npm install"
    }
}

fn command(name: &str, run: &str) -> StarterCommand {
    StarterCommand {
        name: name.to_string(),
        run: run.to_string(),
    }
}

fn detect_javascript(files: &AppFiles) -> Option<DetectedApp> {
    let package: serde_json::Value = serde_json::from_str(files.get("package.json")?).ok()?;
    let depends = |name: &str| {
        ["dependencies", "devDependencies"]
            .iter()
            .any(|group| package.get(group).and_then(|all| all.get(name)).is_some())
    };
    // An Expo app and an Expo library's host both depend on React Native.
    let framework = if depends("expo") {
        AppFramework::Expo
    } else if depends("react-native") {
        AppFramework::ReactNative
    } else if depends("@capacitor/core") {
        AppFramework::Capacitor
    } else {
        return None;
    };
    let script = |name: &str| package.get("scripts")?.get(name)?.as_str();

    let has_android = ["android/app/build.gradle", "android/app/build.gradle.kts"]
        .iter()
        .any(|name| files.contains_key(*name));
    let mut prepare = vec![command(INSTALL_PACKAGES, install_command(files, &package))];
    // What `npm init` writes always fails.
    if script("test").is_some_and(|test| !test.contains("no test specified")) {
        prepare.push(command("Tests", "npm test"));
    }
    let variant = match framework {
        AppFramework::Capacitor => {
            if script("build").is_some() {
                prepare.push(command("Build the web app", "npm run build"));
            }
            prepare.push(command("Copy it into Android", "npx cap sync android"));
            "debug"
        }
        AppFramework::Expo if !has_android => {
            prepare.push(command(
                "Generate the Android project",
                "npx expo prebuild --platform android --no-install",
            ));
            "release"
        }
        // A debug build of React Native has no JavaScript in it: it loads
        // that from the developer's computer.
        _ => "release",
    };
    let task = match variant {
        "debug" => "assembleDebug",
        _ => "assembleRelease",
    };
    // A generated project is a new folder in every build, so only Gradle's
    // build cache can carry work over.
    let cached = if has_android { "" } else { " --build-cache" };
    let starters = if has_android || framework == AppFramework::Expo {
        vec![AppStarter {
            platform: BuildPlatform::Android,
            prepare,
            build: format!("cd android && ./gradlew app:{task}{cached}"),
            artifacts: vec!["android/app/build/outputs/apk/**/*.apk".to_string()],
        }]
    } else {
        Vec::new()
    };
    Some(DetectedApp {
        framework,
        name: package
            .get("name")
            .and_then(serde_json::Value::as_str)
            .map(str::to_string),
        starters,
    })
}

/// What the settings file of another framework's `android` folder mentions.
/// That folder is a Gradle project too, but the app is the folder above it.
const HOSTED_GRADLE_MARKERS: [&str; 6] = [
    "dev.flutter",
    "flutter.sdk",
    "flutter_tools",
    "react-native",
    "expo-modules",
    "capacitor",
];

fn detect_gradle(files: &AppFiles) -> Option<DetectedApp> {
    let settings = gradle_settings(files)?;
    if HOSTED_GRADLE_MARKERS
        .iter()
        .any(|marker| settings.contains(marker))
    {
        return None;
    }
    let module = gradle_module_files(files)
        .into_iter()
        .find(|file| files.get(file).is_some_and(|text| builds_an_app(text)))?;
    let module = module.rsplit_once('/')?.0;
    let name = settings
        .lines()
        .find_map(|line| line.trim().strip_prefix("rootProject.name"))
        .and_then(|rest| quoted(rest).next())
        .map(str::to_string);
    Some(DetectedApp {
        framework: AppFramework::Android,
        name,
        starters: vec![AppStarter {
            platform: BuildPlatform::Android,
            prepare: Vec::new(),
            build: format!("./gradlew :{}:assembleDebug", module.replace('/', ":")),
            artifacts: vec![format!("{module}/build/outputs/apk/**/*.apk")],
        }],
    })
}

/// The app in `files`, when it is a kind Oore knows besides Flutter.
pub fn detect(files: &AppFiles) -> Option<DetectedApp> {
    detect_javascript(files).or_else(|| detect_gradle(files))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_android_folder_of_a_flutter_app_is_not_an_app_of_its_own() {
        let build = "plugins { id \"com.android.application\" }";
        let flutter = files(&[
            (
                "settings.gradle",
                "pluginManagement { includeBuild(\"$flutterSdkPath/packages/flutter_tools/gradle\") }\nplugins { id \"dev.flutter.flutter-plugin-loader\" version \"1.0.0\" }\ninclude \":app\"",
            ),
            ("app/build.gradle", build),
        ]);
        assert_eq!(detect(&flutter), None);
        let native = files(&[
            ("settings.gradle", "include ':app'"),
            ("app/build.gradle", build),
        ]);
        assert!(detect(&native).is_some());
    }

    #[test]
    fn a_starter_moves_into_the_apps_folder() {
        let starter = AppStarter {
            platform: BuildPlatform::Android,
            prepare: vec![command("Get packages", "flutter pub get")],
            build: "flutter build apk --debug".to_string(),
            artifacts: vec!["build/app/outputs/flutter-apk/*.apk".to_string()],
        };
        assert_eq!(starter.clone().in_folder("."), starter);
        let moved = starter.clone().in_folder("apps/mobile/");
        assert_eq!(moved.prepare[0].run, "cd apps/mobile && flutter pub get");
        assert_eq!(moved.build, "cd apps/mobile && flutter build apk --debug");
        assert_eq!(
            moved.artifacts,
            ["apps/mobile/build/app/outputs/flutter-apk/*.apk"]
        );
        let spaced = starter.in_folder("my app");
        assert_eq!(spaced.build, "cd 'my app' && flutter build apk --debug");
    }

    fn files(entries: &[(&str, &str)]) -> AppFiles {
        entries
            .iter()
            .map(|(path, text)| (path.to_string(), text.to_string()))
            .collect()
    }

    fn starter(app: &DetectedApp) -> &AppStarter {
        let [starter] = app.starters.as_slice() else {
            panic!("{app:?}")
        };
        starter
    }

    fn prepares(app: &DetectedApp) -> Vec<&str> {
        starter(app)
            .prepare
            .iter()
            .map(|command| command.run.as_str())
            .collect()
    }

    #[test]
    fn react_native_builds_a_release_that_carries_its_javascript() {
        let app = detect(&files(&[
            (
                "package.json",
                r#"{"name":"hello","packageManager":"yarn@4.9.2","scripts":{"test":"jest"},"dependencies":{"react-native":"0.89.1"}}"#,
            ),
            ("yarn.lock", ""),
            ("android/app/build.gradle", ""),
        ]))
        .unwrap();
        assert_eq!(app.framework, AppFramework::ReactNative);
        assert_eq!(app.name.as_deref(), Some("hello"));
        assert_eq!(prepares(&app), ["yarn install --immutable", "npm test"]);
        assert_eq!(
            starter(&app).build,
            "cd android && ./gradlew app:assembleRelease"
        );
    }

    #[test]
    fn expo_generates_android_only_when_the_repository_has_none() {
        let package = r#"{"dependencies":{"expo":"~58.0.0","react-native":"0.88.2"}}"#;
        let managed = detect(&files(&[
            ("package.json", package),
            ("package-lock.json", ""),
        ]))
        .unwrap();
        assert_eq!(managed.framework, AppFramework::Expo);
        assert_eq!(
            prepares(&managed),
            [
                "npm ci",
                "npx expo prebuild --platform android --no-install"
            ]
        );
        let committed = detect(&files(&[
            ("package.json", package),
            ("android/app/build.gradle", ""),
        ]))
        .unwrap();
        assert_eq!(prepares(&committed), ["npm install"]);
    }

    #[test]
    fn capacitor_builds_its_web_app_first() {
        let app = detect(&files(&[
            (
                "package.json",
                r#"{"scripts":{"build":"vite build","test":"echo \"Error: no test specified\" && exit 1"},"dependencies":{"@capacitor/core":"^9"}}"#,
            ),
            ("pnpm-lock.yaml", ""),
            ("android/app/build.gradle", ""),
        ]))
        .unwrap();
        assert_eq!(
            prepares(&app),
            [
                "pnpm install --frozen-lockfile",
                "npm run build",
                "npx cap sync android"
            ]
        );
        assert!(starter(&app).build.ends_with("app:assembleDebug"));
    }

    #[test]
    fn a_gradle_build_finds_the_module_that_is_an_app() {
        let settings = "rootProject.name = \"Hello\"\n// include(\":old\")\ninclude(\":shared\")\ninclude(\n    \":core:ui\",\n    \":androidApp\",\n)\nincludeBuild(\"build-logic\")\n";
        let mut found = files(&[("settings.gradle.kts", settings)]);
        assert_eq!(
            gradle_modules(settings),
            ["shared", "core/ui", "androidApp"]
        );
        assert_eq!(
            gradle_module_files(&found)[0],
            "androidApp/build.gradle.kts"
        );
        // Libraries only: nothing to build.
        assert_eq!(detect(&found), None);
        found.insert(
            "shared/build.gradle.kts".into(),
            "plugins { id(\"com.android.library\") }".into(),
        );
        found.insert(
            "androidApp/build.gradle.kts".into(),
            "plugins { alias(libs.plugins.android) }\nandroid { defaultConfig {\n  applicationId = \"a.b\"\n} }".into(),
        );
        let app = detect(&found).unwrap();
        assert_eq!(app.framework, AppFramework::Android);
        assert_eq!(app.name.as_deref(), Some("Hello"));
        assert_eq!(starter(&app).build, "./gradlew :androidApp:assembleDebug");
        assert_eq!(
            starter(&app).artifacts,
            ["androidApp/build/outputs/apk/**/*.apk"]
        );
    }

    #[test]
    fn groovy_settings_list_modules_after_commas() {
        assert_eq!(
            gradle_modules("include ':app', ':lib'\ninclude ':a',\n  ':b'\nproject(':c')\n"),
            ["app", "lib", "a", "b"]
        );
    }

    #[test]
    fn a_web_project_is_no_app() {
        assert_eq!(
            detect(&files(&[(
                "package.json",
                r#"{"dependencies":{"react":"19"}}"#
            )])),
            None
        );
    }

    #[test]
    fn a_monorepo_installs_its_packages_where_the_lock_file_is() {
        let files = AppFiles::from([
            (
                "package.json".to_string(),
                r#"{"dependencies":{"react-native":"0.84"},"scripts":{"test":"jest"}}"#.to_string(),
            ),
            ("android/app/build.gradle".to_string(), String::new()),
        ]);
        let app = detect(&files).unwrap();
        assert!(app.is_unlocked(&files));
        let workspace = AppFiles::from([
            (
                "package.json".to_string(),
                r#"{"packageManager":"yarn@4.9.2"}"#.to_string(),
            ),
            ("yarn.lock".to_string(), String::new()),
        ]);
        let runs = |app: DetectedApp| {
            app.starters[0]
                .prepare
                .iter()
                .map(|command| command.run.clone())
                .collect::<Vec<_>>()
        };
        assert_eq!(
            runs(app.clone().in_folder("apps/mobile", Some(("", &workspace)))),
            ["yarn install --immutable", "cd apps/mobile && npm test"]
        );
        assert_eq!(
            runs(
                app.clone()
                    .in_folder("js/apps/mobile", Some(("js", &workspace)))
            )[0],
            "cd js && yarn install --immutable"
        );
        assert_eq!(
            runs(app.in_folder("mobile", None))[0],
            "cd mobile && npm install"
        );
        assert_eq!(
            folders_above("js/apps/mobile").collect::<Vec<_>>(),
            ["js/apps", "js", ""]
        );
        assert_eq!(folders_above("").count(), 0);
    }
}

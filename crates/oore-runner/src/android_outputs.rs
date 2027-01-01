//! Which steps build an Android app and which files they leave, for any
//! framework: the files the workflow names as artifacts, and Flutter's own
//! output folder.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use oore_contract::pipeline_config::{PlanStep, StepPhase};
use oore_contract::{AndroidSigningBuildType, BuildPlatform};

use crate::{artifact_pattern_matches, walk_artifact_candidates};

/// What a build left: its workspace and the files the workflow names in it.
#[derive(Clone, Copy)]
pub(crate) struct BuildFiles<'a> {
    pub(crate) workspace: &'a Path,
    pub(crate) artifact_patterns: &'a [String],
}

const FLUTTER_OUTPUT_DIR: &str = "build/app/outputs";

/// Whether `step` builds the Android app. A target's step says so. An older
/// configuration's build commands have no platform, so those count when the
/// build is for Android alone or the command is one that packages an app.
pub(crate) fn builds_android(step: &PlanStep, platforms: &[BuildPlatform]) -> bool {
    if step.phase != StepPhase::Build {
        return false;
    }
    match &step.platform {
        Some(platform) => *platform == BuildPlatform::Android,
        None => {
            platforms == [BuildPlatform::Android]
                || ["flutter build apk", "flutter build appbundle", "gradlew"]
                    .iter()
                    .any(|command| step.run.contains(command))
        }
    }
}

/// The build type `command` packages, when it says so: one of Flutter's
/// packaging commands, or Gradle tasks of one build type. Gradle's injected
/// signing covers every variant, so a command that also makes the other type,
/// or hides what it makes, gets no key; its files are signed after the build.
pub(crate) fn command_build_type(command: &str) -> Option<AndroidSigningBuildType> {
    let mut found = None;
    for part in command.split(['\n', ';', '&', '|']) {
        let build_type =
            if part.contains("flutter build apk") || part.contains("flutter build appbundle") {
                if part.split_whitespace().any(|word| word == "--debug") {
                    AndroidSigningBuildType::Debug
                } else {
                    AndroidSigningBuildType::Release
                }
            } else if part.contains("gradle") {
                // Not `--debug`, which is Gradle's log level.
                match (part.contains("Debug"), part.contains("Release")) {
                    (true, false) => AndroidSigningBuildType::Debug,
                    (false, true) => AndroidSigningBuildType::Release,
                    (true, true) => return None,
                    (false, false) => continue,
                }
            } else {
                continue;
            };
        if found.is_some_and(|earlier| earlier != build_type) {
            return None;
        }
        found = Some(build_type);
    }
    found
}

/// Whether Gradle names `build_type` in the file (`app-prod-debug.apk`) or in
/// its folder (`bundle/prodDebug`).
fn names_build_type(path: &Path, build_type: &str) -> bool {
    let name = |part: Option<&std::ffi::OsStr>| {
        part.and_then(|part| part.to_str())
            .unwrap_or_default()
            .to_ascii_lowercase()
    };
    name(path.file_stem())
        .split('-')
        .any(|part| part == build_type)
        || name(path.parent().and_then(Path::file_name)).ends_with(build_type)
}

/// The build type whose key signs `path`. A renamed file does not say, so a
/// build whose every command is a debug one decides for it.
pub(crate) fn output_build_type(path: &Path, debug_commands: bool) -> AndroidSigningBuildType {
    if names_build_type(path, "debug") || (debug_commands && !names_build_type(path, "release")) {
        AndroidSigningBuildType::Debug
    } else {
        AndroidSigningBuildType::Release
    }
}

/// Whether `relative` is a package Gradle keeps for itself in its
/// intermediates: an unfinished, unsigned copy.
pub(crate) fn is_unfinished_package(relative: &str) -> bool {
    has_extension(Path::new(relative), &["apk", "aab"])
        && relative.split('/').any(|part| part == "intermediates")
}

fn has_extension(path: &Path, extensions: &[&str]) -> bool {
    path.extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| extensions.contains(&extension))
}

/// The files with one of `extensions` that the workflow names as artifacts.
fn named_outputs(workspace: &Path, patterns: &[String], extensions: &[&str]) -> Vec<PathBuf> {
    walk_artifact_candidates(workspace)
        .into_iter()
        .filter(|path| has_extension(path, extensions))
        .filter(|path| {
            let Some(relative) = path.strip_prefix(workspace).ok().and_then(Path::to_str) else {
                return false;
            };
            !is_unfinished_package(relative)
                && patterns
                    .iter()
                    .any(|pattern| artifact_pattern_matches(pattern, relative))
        })
        .collect()
}

fn flutter_outputs(workspace: &Path, extensions: &[&str]) -> Vec<PathBuf> {
    walk_artifact_candidates(&workspace.join(FLUTTER_OUTPUT_DIR))
        .into_iter()
        .filter(|path| has_extension(path, extensions))
        .collect()
}

/// Every APK and App Bundle the build made.
pub(crate) fn packages(workspace: &Path, patterns: &[String]) -> Vec<PathBuf> {
    let extensions = ["apk", "aab"];
    let mut found = BTreeSet::from_iter(flutter_outputs(workspace, &extensions));
    found.extend(named_outputs(workspace, patterns, &extensions));
    found.into_iter().collect()
}

/// The App Bundle the store upload sends: the only one, or among several the
/// only release build, or else the only one that is not a debug build. Flutter's folder comes first, because the artifacts
/// may hold a copy of the bundle in it.
pub(crate) fn find_bundle(workspace: &Path, patterns: &[String]) -> anyhow::Result<PathBuf> {
    let mut bundles = flutter_outputs(workspace, &["aab"]);
    if bundles.is_empty() {
        bundles = named_outputs(workspace, patterns, &["aab"]);
    }
    if bundles.len() > 1 {
        let release = |path: &PathBuf| names_build_type(path, "release");
        if bundles.iter().any(release) {
            bundles.retain(release);
        } else {
            bundles.retain(|path| !names_build_type(path, "debug"));
        }
    }
    bundles.sort();
    match bundles.as_slice() {
        [bundle] => Ok(bundle.clone()),
        [] => anyhow::bail!(
            "No release App Bundle found. The build has to make an .aab file, with `flutter build appbundle` or Gradle's `bundleRelease`, and the android target's artifacts have to name it."
        ),
        many => anyhow::bail!(
            "Found {} release App Bundles ({}); build a single flavor per pipeline to publish",
            many.len(),
            many.iter()
                .filter_map(|path| path.strip_prefix(workspace).ok())
                .map(|path| path.display().to_string())
                .collect::<Vec<_>>()
                .join(", ")
        ),
    }
}

/// The R8 mapping Gradle writes next to a bundle:
/// `outputs/mapping/<variant>/mapping.txt` for `outputs/bundle/<variant>`.
pub(crate) fn mapping_for_bundle(bundle: &Path) -> Option<PathBuf> {
    let variant = bundle.parent()?;
    let bundles = variant.parent()?;
    if bundles.file_name()? != "bundle" {
        return None;
    }
    let mapping = bundles
        .parent()?
        .join("mapping")
        .join(variant.file_name()?)
        .join("mapping.txt");
    mapping.is_file().then_some(mapping)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::TempDir;

    fn step(run: &str, platform: Option<BuildPlatform>) -> PlanStep {
        PlanStep {
            name: "Build".into(),
            phase: StepPhase::Build,
            run: run.into(),
            source: "test".into(),
            platform,
            flavor: None,
            test_report: None,
            device: None,
        }
    }

    #[test]
    fn an_android_build_is_known_by_its_target_not_its_command() {
        let both = [BuildPlatform::Android, BuildPlatform::Ios];
        for command in ["./gradlew bundleRelease", "fvm flutter build apk", "make"] {
            assert!(builds_android(
                &step(command, Some(BuildPlatform::Android)),
                &both
            ));
        }
        assert!(!builds_android(
            &step("make", Some(BuildPlatform::Ios)),
            &both
        ));
        assert!(builds_android(&step("make", None), &both[..1]));
        assert!(!builds_android(&step("make", None), &both));
        assert!(builds_android(
            &step("cd app && flutter build apk", None),
            &both
        ));
    }

    #[test]
    fn files_say_which_key_signs_them() {
        use AndroidSigningBuildType::{Debug, Release};
        for (path, build_type) in [
            ("out/app-release.aab", Release),
            ("out/app-release-unsigned.apk", Release),
            ("out/app-prod-debug.apk", Debug),
            ("bundle/prodDebug/app.aab", Debug),
            ("out/debugger.apk", Release),
        ] {
            assert_eq!(output_build_type(Path::new(path), false), build_type);
        }
        assert_eq!(output_build_type(Path::new("app.apk"), true), Debug);
        assert_eq!(
            output_build_type(Path::new("app-release.aab"), true),
            Release
        );
    }

    #[test]
    fn gradle_gets_a_key_only_for_one_known_build_type() {
        use AndroidSigningBuildType::{Debug, Release};
        for (command, build_type) in [
            ("flutter build apk --debug", Some(Debug)),
            ("cd app && fvm flutter build appbundle", Some(Release)),
            ("./gradlew assembleDebug", Some(Debug)),
            ("./gradlew bundleRelease --debug", Some(Release)),
            ("./gradlew assembleDebug assembleRelease", None),
            ("flutter build apk --debug && flutter build appbundle", None),
            ("npm run android:debug", None),
            ("flutter build aar", None),
        ] {
            assert_eq!(command_build_type(command), build_type, "{command}");
        }
    }

    #[test]
    fn packages_follow_the_named_artifacts() {
        let root = TempDir::new("oore-android-packages");
        let bundle = root.write("androidApp/build/outputs/bundle/release/app.aab", "");
        root.write(
            "androidApp/build/intermediates/intermediary_bundle/release/app.aab",
            "",
        );
        root.write("vendor/other.apk", "");
        let mapping = root.write("androidApp/build/outputs/mapping/release/mapping.txt", "");

        assert!(packages(root.path(), &[]).is_empty());
        let patterns = ["androidApp/**/*.aab".to_string()];
        assert_eq!(
            packages(root.path(), &patterns),
            std::slice::from_ref(&bundle)
        );
        assert_eq!(find_bundle(root.path(), &patterns).unwrap(), bundle);
        assert_eq!(mapping_for_bundle(&bundle), Some(mapping));
    }

    #[test]
    fn the_release_bundle_wins_over_other_build_types() {
        let root = TempDir::new("oore-android-types");
        let bundle = root.write("build/app/outputs/bundle/release/app-release.aab", "");
        root.write("build/app/outputs/bundle/profile/app-profile.aab", "");
        assert_eq!(find_bundle(root.path(), &[]).unwrap(), bundle);
    }

    #[test]
    fn a_copy_in_the_artifacts_does_not_hide_flutters_bundle() {
        let root = TempDir::new("oore-android-copy");
        let bundle = root.write("build/app/outputs/bundle/release/app-release.aab", "");
        root.write("dist/app.aab", "");
        let patterns = ["dist/*.aab".to_string()];
        assert_eq!(find_bundle(root.path(), &patterns).unwrap(), bundle);
        // Both leave the machine, so both are signed.
        assert_eq!(packages(root.path(), &patterns).len(), 2);
    }
}

//! The one log line that explains a failed build, with the likely cause in
//! plain words, found by matching the failed step's log against the
//! failures app builds commonly hit.

use std::sync::Arc;

use axum::Json;
use axum::extract::{Path, State};
use oore_contract::{BuildFailureHint, BuildFailureHintResponse, StepResult};
use sqlx::{Row, SqlitePool};

use crate::AppState;
use crate::extractors::AuthUser;
use crate::logs::require_build_log_read;
use crate::util::{ApiResult, map_store_error};

/// Log rows read from the end of a build; the failure is near the end.
const MAX_LOG_ROWS: i64 = 20_000;
const MAX_LINE_CHARS: usize = 400;
const STEP_MARKER: &str = "[oore-step] ";

struct Pattern {
    /// Lowercase text the line contains.
    needle: &'static str,
    category: &'static str,
    cause: &'static str,
    fix: Option<&'static str>,
}

/// Lines Gradle prints above the real cause: a later known line replaces one.
const OPENING_NEEDLES: &[&str] = &[
    "could not resolve all",
    // pub prints it above every SDK complaint, null safety among them.
    "the current dart sdk version is",
];

const PATTERNS: &[Pattern] = &[
    Pattern {
        needle: "gradlew: permission denied",
        category: "gradle",
        cause: "The repository keeps `gradlew` as a file that cannot run, as Git on Windows does.",
        fix: Some("Run `git update-index --chmod=+x gradlew` in its folder, commit and push."),
    },
    Pattern {
        needle: "invalid source release: 21",
        category: "java",
        cause: "The app needs Java 21, and the build ran with an older one.",
        fix: Some(
            "Set `JAVA_HOME` under `env` in `.oore.yaml` to a Java 21 on the runner. Oore's Docker image has one in /opt/java/21.",
        ),
    },
    Pattern {
        needle: "no space left on device",
        category: "disk",
        cause: "The runner ran out of disk space.",
        fix: Some("Free space on the runner, or lower how long build files are kept."),
    },
    Pattern {
        needle: "errsecinternalcomponent",
        category: "signing",
        cause: "The keychain was locked when Xcode tried to sign.",
        fix: Some(
            "Run the build again. If it keeps happening, restart the runner so Oore can unlock its keychain.",
        ),
    },
    Pattern {
        needle: "no signing certificate",
        category: "signing",
        cause: "Xcode found no certificate to sign with.",
        fix: Some(
            "Check the signing files on the app's Settings tab: the certificate must match the profile's team and type.",
        ),
    },
    Pattern {
        needle: "profiles that are still valid",
        category: "signing",
        cause: "The app has no provisioning profile that is still valid.",
        fix: Some(
            "Make a new profile on Apple's developer site and replace the old one on the app's Settings tab.",
        ),
    },
    Pattern {
        needle: "no valid provisioning profile matches bundle id",
        category: "signing",
        cause: "One of the app's bundle IDs has no valid provisioning profile.",
        fix: Some(
            "Add a profile for the bundle ID the log names on the app's Settings tab. An app extension needs its own.",
        ),
    },
    Pattern {
        needle: "provisioning profile",
        category: "signing",
        cause: "The provisioning profile does not fit this app or certificate.",
        fix: Some("Check the bundle ID, team and expiry of the profile on the app's Settings tab."),
    },
    Pattern {
        needle: "code signing is required",
        category: "signing",
        cause: "Xcode needs signing for this build and none was set up.",
        fix: Some(
            "Add iOS signing files on the app's Settings tab and name them under `signing` in `.oore.yaml`, or build with --no-codesign.",
        ),
    },
    Pattern {
        needle: "keystore was tampered with",
        category: "signing",
        cause: "The Android keystore password is wrong.",
        fix: Some("Add the keystore again with the right passwords on the app's Settings tab."),
    },
    Pattern {
        needle: "cocoapods could not find compatible versions",
        category: "cocoapods",
        cause: "CocoaPods could not find versions of the pods that fit together.",
        fix: Some(
            "Run `pod repo update` or delete ios/Podfile.lock, then raise the iOS deployment target if a pod needs it.",
        ),
    },
    Pattern {
        needle: "error running pod install",
        category: "cocoapods",
        cause: "pod install failed.",
        fix: Some("Run `pod install --repo-update` in ios/ locally to see the full error."),
    },
    // Before "version solving failed": pub ends this line with it too.
    Pattern {
        needle: "from path which doesn't exist",
        category: "flutter",
        cause: "A package the app takes from a folder is not in the checkout.",
        fix: Some(
            "If the folder is a Git submodule, check that the runner can read its repository. Otherwise commit the folder, or add a step that fetches it.",
        ),
    },
    Pattern {
        needle: "version solving failed",
        category: "dart",
        cause: "pub could not find package versions that fit together.",
        fix: Some(
            "Loosen the version constraint named above, or run `flutter pub upgrade` locally.",
        ),
    },
    Pattern {
        needle: "is lower than flutter's minimum supported version",
        category: "flutter",
        cause: "The runner's Flutter is newer than this app's Android project allows.",
        fix: Some(
            "Pin the Flutter version the app is built with: `flutter: <version>` under `app:` in the pipeline file, or a .fvmrc. Or upgrade the Android project as the line above says.",
        ),
    },
    Pattern {
        needle: "the current dart sdk version is",
        category: "flutter",
        cause: "A package needs a newer Flutter than the runner has.",
        fix: Some("Pin a newer Flutter for the pipeline, or update Flutter on the runner."),
    },
    Pattern {
        needle: "unsupported class file major version",
        category: "gradle",
        cause: "Gradle and the runner's Java version do not fit together.",
        fix: Some(
            "Upgrade the Gradle wrapper (8.5 or newer runs on Java 21), or point JAVA_HOME at an older Java such as 17 under `env:` in the pipeline file.",
        ),
    },
    Pattern {
        needle: ".g.dart': no such file or directory",
        category: "dart",
        cause: "The app needs code that build_runner generates, and no step generated it.",
        fix: Some(
            "Add a step before the build: `dart run build_runner build --delete-conflicting-outputs`.",
        ),
    },
    Pattern {
        needle: ".freezed.dart': no such file or directory",
        category: "dart",
        cause: "The app needs code that build_runner generates, and no step generated it.",
        fix: Some(
            "Add a step before the build: `dart run build_runner build --delete-conflicting-outputs`.",
        ),
    },
    Pattern {
        needle: "or higher to enable null safety",
        category: "flutter",
        cause: "The app is from before Dart's null safety, and the runner's Flutter no longer builds such apps.",
        fix: Some(
            "Pin the Flutter the app was last built with (2.x or older): `flutter: <version>` under `app:` in the pipeline file, or a .fvmrc.",
        ),
    },
    Pattern {
        needle: "signingconfigdata.storefile' specifies file",
        category: "signing",
        cause: "The app's Gradle file signs this build with a keystore that is not in the repository.",
        fix: Some(
            "Add an Android keystore to the pipeline in Oore, which then signs the build, or make the Gradle file skip signing when its key file is missing.",
        ),
    },
    Pattern {
        needle: "gradle build daemon disappeared unexpectedly",
        category: "gradle",
        cause: "Gradle was killed mid-build, most often because the runner ran out of memory.",
        fix: Some(
            "Run fewer builds at once on the runner or give it more memory. A large `-Xmx` in android/gradle.properties can ask for more than the runner has.",
        ),
    },
    // After the generated-code patterns above: those name the better fix.
    Pattern {
        needle: "error: error when reading '",
        category: "dart",
        cause: "The app imports a file that is not in the repository, often a settings or keys file that Git ignores.",
        fix: Some(
            "Add a step before the build that writes the file, with its values kept as secrets in Oore.",
        ),
    },
    Pattern {
        needle: "null cannot be cast to non-null type kotlin.string",
        category: "gradle",
        cause: "The app's Gradle file reads a value that is not there, most often from android/key.properties, which the repository does not ship.",
        fix: Some(
            "Make the Gradle file sign only when key.properties exists, and add the keystore to the pipeline in Oore, which then signs the build.",
        ),
    },
    Pattern {
        needle: "java heap space",
        category: "gradle",
        cause: "Gradle ran out of memory.",
        fix: Some("Raise org.gradle.jvmargs in android/gradle.properties, for example -Xmx4g."),
    },
    Pattern {
        needle: "sdk location not found",
        category: "gradle",
        cause: "Gradle could not find the Android SDK.",
        fix: Some("Set ANDROID_HOME on the runner."),
    },
    // "License for package … accepted." is printed by builds that work.
    Pattern {
        needle: "licences have not been accepted",
        category: "gradle",
        cause: "An Android SDK license has not been accepted on the runner.",
        fix: Some("Run `flutter doctor --android-licenses` on the runner."),
    },
    Pattern {
        needle: "licenses have not been accepted",
        category: "gradle",
        cause: "An Android SDK license has not been accepted on the runner.",
        fix: Some("Run `flutter doctor --android-licenses` on the runner."),
    },
    Pattern {
        needle: "status code 429",
        category: "network",
        cause: "A package server refused the download: too many requests came from the runner's network.",
        fix: Some("Run the build again in a few minutes."),
    },
    Pattern {
        needle: "rustbuilder: failed to invoke",
        category: "toolchain",
        cause: "The app builds Rust code, and the runner has no Rust.",
        fix: Some("Install rustup on the runner (https://rustup.rs), then run the build again."),
    },
    Pattern {
        needle: "starting process 'command 'cargo''",
        category: "toolchain",
        cause: "The app builds Rust code, and the runner has no Rust.",
        fix: Some("Install rustup on the runner (https://rustup.rs), then run the build again."),
    },
    Pattern {
        needle: "a problem occurred starting process 'command '",
        category: "toolchain",
        cause: "The app's Gradle build runs a program the runner does not have.",
        fix: Some("Install the program named above on the runner, then run the build again."),
    },
    Pattern {
        needle: "rustup: command not found",
        category: "toolchain",
        cause: "The app builds Rust code, and the runner has no Rust.",
        fix: Some("Install rustup on the runner (https://rustup.rs), then run the build again."),
    },
    Pattern {
        needle: "cargo: command not found",
        category: "toolchain",
        cause: "The app builds Rust code, and the runner has no Rust.",
        fix: Some("Install rustup on the runner (https://rustup.rs), then run the build again."),
    },
    Pattern {
        needle: "could not resolve all",
        category: "gradle",
        cause: "Gradle could not download a dependency.",
        fix: Some(
            "Check the version and repository of the dependency named above, and the runner's network.",
        ),
    },
    Pattern {
        needle: "requires a newer version of xcode",
        category: "xcode",
        cause: "The project needs a newer Xcode than the runner has.",
        fix: Some("Update Xcode on the runner, or pick a runner with a newer one."),
    },
    Pattern {
        needle: "unable to find a destination",
        category: "xcode",
        cause: "Xcode has no simulator or device for the requested destination.",
        fix: Some("Install the iOS platform in Xcode on the runner."),
    },
    Pattern {
        needle: "swift compiler error",
        category: "xcode",
        cause: "Swift code failed to compile.",
        fix: None,
    },
    Pattern {
        needle: "framework not found",
        category: "xcode",
        cause: "The linker could not find a framework.",
        fix: Some("Run pod install again, or check the framework is added to the target."),
    },
    Pattern {
        needle: "could not resolve host",
        category: "network",
        cause: "The runner could not reach a server.",
        fix: Some("Check the runner's network and DNS, then run the build again."),
    },
    Pattern {
        needle: "connection timed out",
        category: "network",
        cause: "A download timed out.",
        fix: Some("Run the build again; check the runner's network if it keeps happening."),
    },
];

fn hint(
    step: Option<&str>,
    line: &str,
    sequence: i64,
    category: &str,
    cause: &str,
    fix: Option<&str>,
) -> BuildFailureHint {
    BuildFailureHint {
        step: step.map(str::to_string),
        line: crate::util::shortened(line.trim(), MAX_LINE_CHARS),
        sequence,
        category: category.to_string(),
        cause: cause.to_string(),
        fix: fix.map(str::to_string),
    }
}

pub(crate) fn step_started(line: &str) -> Option<String> {
    step_marker(line).and_then(|(started, name)| started.then_some(name))
}

/// The step that starts (true) or ends (false) with this log line.
pub(crate) fn step_marker(line: &str) -> Option<(bool, String)> {
    let json = line.trim().strip_prefix(STEP_MARKER)?;
    let value: serde_json::Value = serde_json::from_str(json).ok()?;
    let name = value.get("name")?.as_str()?.to_string();
    Some((value.get("event")?.as_str()? == "start", name))
}

/// A Dart compile error: `lib/main.dart:12:5: Error: ...`.
fn is_dart_error(lower: &str) -> bool {
    lower
        .split_once(".dart:")
        .is_some_and(|(_, rest)| rest.contains(": error:"))
}

/// Finds the line that explains the failure. `lines` are (sequence, text)
/// in log order; only lines of `failed_step` count when it is known.
pub(crate) fn find_hint<'a>(
    lines: impl IntoIterator<Item = (i64, &'a str)>,
    failed_step: Option<&str>,
) -> Option<BuildFailureHint> {
    let mut current: Option<String> = None;
    let mut known: Option<BuildFailureHint> = None;
    let mut gradle: Option<BuildFailureHint> = None;
    let mut generic: Option<BuildFailureHint> = None;
    let mut gradle_wrong_next = false;
    let mut known_is_opening = false;
    for (sequence, text) in lines {
        for line in text.lines() {
            if let Some(name) = step_started(line) {
                current = Some(name);
                gradle_wrong_next = false;
                continue;
            }
            if failed_step.is_some() && current.as_deref() != failed_step {
                continue;
            }
            let step = current.as_deref();
            let lower = line.trim().to_lowercase();
            if lower.is_empty() {
                continue;
            }
            let found =
                |category, cause, fix| Some(hint(step, line, sequence, category, cause, fix));
            // Gradle often names only the task here and the cause further down.
            if std::mem::take(&mut gradle_wrong_next) && gradle.is_none() {
                gradle = found("gradle", "A Gradle task failed.", None);
            }
            if lower == "* what went wrong:" {
                gradle_wrong_next = true;
                continue;
            }
            if known.is_none() || known_is_opening {
                if let Some(pattern) = PATTERNS.iter().find(|p| lower.contains(p.needle)) {
                    let opening = OPENING_NEEDLES.contains(&pattern.needle);
                    if known.is_none() || !opening {
                        known = found(pattern.category, pattern.cause, pattern.fix);
                        known_is_opening = opening;
                    }
                } else if known.is_some() {
                } else if is_dart_error(&lower) {
                    known = found("dart", "Dart code failed to compile.", None);
                }
            }
            if generic.is_none()
                && (lower.starts_with("error")
                    || lower.contains(" error:")
                    || lower.starts_with("failure:"))
            {
                generic = found("other", "The step stopped at this error.", None);
            }
        }
    }
    known.or(gradle).or(generic)
}

/// `GET /v1/builds/{build_id}/failure-hint`
pub async fn get_build_failure_hint(
    State(state): State<Arc<AppState>>,
    auth: AuthUser,
    Path(build_id): Path<String>,
) -> ApiResult<BuildFailureHintResponse> {
    require_build_log_read(&state.db, &auth.0, &build_id).await?;
    load_failure_hint(&state.db, &build_id)
        .await
        .map(|hint| Json(BuildFailureHintResponse { hint }))
        .map_err(map_store_error("Failed to read the build log"))
}

pub(crate) async fn load_failure_hint(
    pool: &SqlitePool,
    build_id: &str,
) -> sqlx::Result<Option<BuildFailureHint>> {
    let row = sqlx::query("SELECT status, step_results FROM builds WHERE id = ?1")
        .bind(build_id)
        .fetch_optional(pool)
        .await?;
    let Some(row) = row else { return Ok(None) };
    let status: String = row.get("status");
    if !matches!(status.as_str(), "failed" | "timed_out") {
        return Ok(None);
    }
    let steps: Vec<StepResult> = row
        .get::<Option<String>, _>("step_results")
        .and_then(|json| serde_json::from_str(&json).ok())
        .unwrap_or_default();
    let failed_step = steps
        .iter()
        .rev()
        .find(|step| step.status == "failed")
        .map(|step| step.name.clone());
    let rows: Vec<(i64, String)> = sqlx::query_as(
        "SELECT sequence, content FROM (SELECT sequence, content FROM build_logs \
         WHERE build_id = ?1 ORDER BY sequence DESC LIMIT ?2) ORDER BY sequence",
    )
    .bind(build_id)
    .bind(MAX_LOG_ROWS)
    .fetch_all(pool)
    .await?;
    let lines = || {
        rows.iter()
            .map(|(sequence, content)| (*sequence, content.as_str()))
    };
    // The step's start marker may be older than the rows read; then any
    // line counts.
    let marker_seen = failed_step.as_deref().is_some_and(|name| {
        lines().any(|(_, text)| {
            text.lines()
                .any(|line| step_started(line).as_deref() == Some(name))
        })
    });
    Ok(find_hint(
        lines(),
        failed_step.as_deref().filter(|_| marker_seen),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn start(name: &str) -> String {
        format!(
            "{STEP_MARKER}{}",
            serde_json::json!({ "event": "start", "name": name, "command": "x" })
        )
    }

    #[test]
    fn gradle_what_went_wrong_names_the_next_line() {
        let log = [
            start("Build Android"),
            "FAILURE: Build failed with an exception.".to_string(),
            "* What went wrong:".to_string(),
            "Execution failed for task ':app:mergeReleaseResources'.".to_string(),
        ];
        let hint = find_hint(
            log.iter().enumerate().map(|(i, l)| (i as i64, l.as_str())),
            Some("Build Android"),
        )
        .unwrap();
        assert_eq!(hint.category, "gradle");
        assert_eq!(hint.sequence, 3);
        assert_eq!(hint.step.as_deref(), Some("Build Android"));
    }

    #[test]
    fn a_cause_gradle_names_further_down_beats_the_task() {
        let log = [
            start("Build Android"),
            "* What went wrong:".to_string(),
            "Execution failed for task ':app:mergeReleaseResources'.".to_string(),
            "> java.io.IOException: No space left on device".to_string(),
        ];
        let hint = find_hint(
            log.iter().enumerate().map(|(i, l)| (i as i64, l.as_str())),
            Some("Build Android"),
        )
        .unwrap();
        assert_eq!((hint.category.as_str(), hint.sequence), ("disk", 3));
    }

    #[test]
    fn an_app_older_than_the_runners_flutter_is_told_to_pin_its_version() {
        // As flutter/samples fails on the newest Flutter.
        let log = [
            start("Build Android"),
            "* What went wrong:".to_string(),
            "An exception occurred applying plugin request [id: 'dev.flutter.flutter-gradle-plugin', version: '1.0.0']".to_string(),
            "> Failed to apply plugin 'dev.flutter.flutter-gradle-plugin'.".to_string(),
            "   > Error: Your project's Gradle version (8.12.0) is lower than Flutter's minimum supported version of 9.3.1. Please upgrade your Gradle version. ".to_string(),
        ];
        let hint = find_hint(
            log.iter().enumerate().map(|(i, l)| (i as i64, l.as_str())),
            Some("Build Android"),
        )
        .unwrap();
        assert_eq!((hint.category.as_str(), hint.sequence), ("flutter", 4));
        assert!(
            hint.fix
                .unwrap()
                .contains("`flutter: <version>` under `app:`")
        );
    }

    fn hint_of(log: &[&str]) -> BuildFailureHint {
        let mut lines = vec![start("Build Android")];
        lines.extend(log.iter().map(|line| line.to_string()));
        find_hint(
            lines
                .iter()
                .enumerate()
                .map(|(i, l)| (i as i64, l.as_str())),
            Some("Build Android"),
        )
        .unwrap()
    }

    #[test]
    fn the_cause_under_could_not_resolve_is_the_one_named() {
        // As flutter_inappwebview's example fails: the licence line is from a
        // check that passed.
        let hint = hint_of(&[
            "Checking the license for package Android SDK Build-Tools 35 in /sdk/licenses",
            "License for package Android SDK Build-Tools 35 accepted.",
            "* What went wrong:",
            "Execution failed for task ':app:compileDebugJavaWithJavac'.",
            "> Could not resolve all files for configuration ':app:debugCompileClasspath'.",
            "   > Failed to transform arm64_v8a_debug-1.0.0.jar",
            "         > Java heap space",
        ]);
        assert_eq!(hint.cause, "Gradle ran out of memory.");

        let hint = hint_of(&[
            "> Could not resolve all files for configuration ':app:debugCompileClasspath'.",
            "   > Could not GET 'https://repo.maven.apache.org/maven2/a/b.pom'. Received status code 429 from server: Too Many Requests",
        ]);
        assert_eq!(hint.category, "network");

        let hint = hint_of(&[
            "> Could not resolve all files for configuration ':app:debugCompileClasspath'.",
            "   > Could not find com.example:missing:1.0.",
        ]);
        assert_eq!(hint.cause, "Gradle could not download a dependency.");
    }

    #[test]
    fn missing_generated_code_is_told_to_run_build_runner() {
        // As harpy fails.
        let hint = hint_of(&[
            "License for package Android SDK Platform 29 accepted.",
            "lib/auth.dart:6:6: Error: Error when reading 'lib/auth.freezed.dart': No such file or directory",
        ]);
        assert!(hint.fix.unwrap().contains("build_runner"));

        // As GitJournal fails: lib/.env.dart is for each developer to write.
        let hint = hint_of(&[
            "lib/error_reporting.dart:12:8: Error: Error when reading 'lib/.env.dart': No such file or directory",
        ]);
        assert!(hint.cause.contains("not in the repository"));
    }

    #[test]
    fn an_app_that_signs_with_a_key_it_does_not_ship_is_told_so() {
        // As miru fails: its debug build signs with the release key.
        let hint = hint_of(&[
            "* What went wrong:",
            "A problem was found with the configuration of task ':app:packageDebug' (type 'PackageApplication').",
            "  - In plugin 'com.android.internal.version-check' type 'com.android.build.gradle.tasks.PackageApplication' property 'signingConfigData.signingConfigData.storeFile' specifies file '/w/android/app/key.jks' which doesn't exist.",
        ]);
        assert_eq!(hint.category, "signing");

        // As FlutterDouBan fails on today's Flutter.
        let hint = hint_of(&[
            r#"The lower bound of "sdk: '>=2.1.0 <3.0.0'" must be 2.12.0'"#,
            "or higher to enable null safety.",
        ]);
        assert!(hint.cause.contains("null safety"));

        // As ollama-app fails: it casts keystoreProperties["keyAlias"].
        let hint = hint_of(&[
            "* What went wrong:",
            "null cannot be cast to non-null type kotlin.String",
        ]);
        assert!(hint.cause.contains("key.properties"));

        // As harmonoid fails without its submodule.
        let hint = hint_of(&[
            r#"Because harmonoid depends on taglib from path which doesn't exist (could not find package taglib at "external/taglib/taglib"), version solving failed."#,
        ]);
        assert!(hint.fix.unwrap().contains("submodule"));

        // As flutter_ui_challenges fails: pub names the SDK first.
        let hint = hint_of(&[
            "The current Dart SDK version is 3.14.4.",
            r#"The lower bound of "sdk: '>=2.0.0-dev.68.0 <3.0.0'" must be 2.12.0 or higher to enable null safety."#,
        ]);
        assert!(hint.cause.contains("null safety"));
        let hint = hint_of(&["The current Dart SDK version is 3.12.2."]);
        assert!(hint.cause.contains("newer Flutter"));

        // As localsend fails on a runner with too little memory.
        let hint = hint_of(&[
            "* What went wrong:",
            "Gradle build daemon disappeared unexpectedly (it may have been killed or may have crashed)",
        ]);
        assert!(hint.cause.contains("out of memory"));
    }

    #[test]
    fn an_app_with_rust_code_is_told_the_runner_needs_rust() {
        // As saber fails on a runner without rustup.
        let hint = hint_of(&[
            r#"[INFO] RustBuilder: Failed to invoke "/home/ci/.cargo/bin/rustup [show, active-toolchain]""#,
            "ProcessException: No such file or directory",
            "* What went wrong:",
            "Execution failed for task ':app:compileFlutterBuildDebug'.",
        ]);
        assert_eq!(hint.category, "toolchain");

        // As rustdesk fails.
        let hint = hint_of(&[
            "* What went wrong:",
            "A problem occurred evaluating project ':app'.",
            "> A problem occurred starting process 'command 'cargo''",
        ]);
        assert_eq!(
            hint.cause,
            "The app builds Rust code, and the runner has no Rust."
        );
    }

    #[test]
    fn a_known_failure_beats_an_earlier_generic_error() {
        let log = [
            start("Install pods"),
            "error: something generic".to_string(),
            "[!] CocoaPods could not find compatible versions for pod \"Firebase\"".to_string(),
        ];
        let hint = find_hint(
            log.iter().enumerate().map(|(i, l)| (i as i64, l.as_str())),
            Some("Install pods"),
        )
        .unwrap();
        assert_eq!(hint.category, "cocoapods");
        assert!(hint.fix.is_some());
    }

    #[test]
    fn only_the_failed_step_counts() {
        let log = [
            start("Analyze"),
            "error: warning treated as error".to_string(),
            start("Build iOS"),
            "lib/main.dart:12:5: Error: Undefined name 'foo'.".to_string(),
        ];
        let hint = find_hint(
            log.iter().enumerate().map(|(i, l)| (i as i64, l.as_str())),
            Some("Build iOS"),
        )
        .unwrap();
        assert_eq!(hint.category, "dart");
        assert_eq!(hint.sequence, 3);
    }

    #[test]
    fn no_line_stands_out_gives_no_hint() {
        let log = [
            start("Build"),
            "Compiling...".to_string(),
            "Done".to_string(),
        ];
        assert!(
            find_hint(
                log.iter().enumerate().map(|(i, l)| (i as i64, l.as_str())),
                Some("Build")
            )
            .is_none()
        );
    }
}

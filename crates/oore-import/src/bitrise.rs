//! Reads `bitrise.yml`.
//!
//! A Bitrise workflow is a list of steps from Bitrise's step library, each
//! a program with inputs. The steps a mobile build is usually made of are
//! turned into the commands they ran; the rest stay in the file as
//! comments and are listed.

use std::collections::{BTreeMap, BTreeSet};

use serde_yaml::Value;

use crate::assemble::{self, Dialect, ROOT, RawStep};
use crate::model::{AppStore, Flow, NoteKind, Notes, Platform, Play, Repo, Source};
use crate::stores;
use crate::yaml::{bool_at, entries, get, items, path, text, text_at, texts_at};

pub const FILE: &str = "bitrise.yml";

/// The variable that stands for the file where `envman add` leaves values.
const ENVMAN: &str = "OORE_BITRISE_ENV";

/// Where the commands written for an Xcode archive put their files.
const XCODE_OUT: &str = "build/oore";

fn var(name: &str) -> Option<&'static str> {
    Some(match name {
        "BITRISE_SOURCE_DIR" => ROOT,
        "BITRISE_GIT_BRANCH" => "$BRANCH",
        "BITRISE_GIT_COMMIT" | "GIT_CLONE_COMMIT_HASH" => "$COMMIT_SHA",
        "BITRISE_BUILD_NUMBER" => "$BUILD_NUMBER",
        "BITRISE_BUILD_SLUG" => "$BUILD_ID",
        "BITRISE_APP_SLUG" => "$PROJECT_ID",
        _ => return None,
    })
}

fn foreign(name: &str) -> bool {
    name.starts_with("BITRISE_") || name.starts_with("BITRISEIO_") || name.starts_with("GIT_CLONE_")
}

pub const DIALECT: Dialect = Dialect {
    source: Source::Bitrise,
    var,
    foreign,
    env_file: Some(ENVMAN),
};

/// The local files a `bitrise.yml` includes, for the caller that loads
/// files from disk.
pub fn included(raw: &str) -> Vec<String> {
    let Ok(root) = crate::yaml::parse(raw) else {
        return Vec::new();
    };
    get(&root, "include")
        .map(items)
        .unwrap_or_default()
        .into_iter()
        .filter(|item| get(item, "repository").is_none())
        .filter_map(|item| text_at(item, "path"))
        .map(|path| path.trim_start_matches("./").to_string())
        .collect()
}

/// Adds an included file to the main one: maps join key by key, lists
/// follow each other, and the main file wins on a plain value.
fn merge(base: &mut Value, other: &Value) {
    match (base, other) {
        (Value::Mapping(base), Value::Mapping(other)) => {
            for (key, value) in other {
                match base.get_mut(key) {
                    Some(mine) => merge(mine, value),
                    None => {
                        base.insert(key.clone(), value.clone());
                    }
                }
            }
        }
        (Value::Sequence(base), Value::Sequence(other)) => base.extend(other.iter().cloned()),
        _ => {}
    }
}

/// `KEY: value` pairs of an `envs` or `inputs` list, whose items are maps
/// of one pair next to `opts`.
fn pairs(list: Option<&Value>) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for item in list.map(items).unwrap_or_default() {
        for (key, value) in entries(item) {
            if key != "opts" {
                out.push((key, text(value).unwrap_or_default()));
            }
        }
    }
    out
}

/// A step's name in the library, without its version or the library's
/// address.
fn step_id(key: &str) -> String {
    let key = key.trim();
    for prefix in ["bundle::", "git::", "path::"] {
        if key.starts_with(prefix) {
            return key.to_string();
        }
    }
    let id = key.rsplit("::").next().unwrap_or(key);
    id.split('@').next().unwrap_or(id).to_string()
}

fn capital(word: &str) -> String {
    let mut chars = word.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().chain(chars).collect(),
        None => String::new(),
    }
}

/// When a step ran, from its `run_if`.
enum When {
    Always,
    /// Never on Oore: switched off, or only after a failure.
    Never,
    /// A shell test of the same meaning.
    Test(String),
    Unknown(String),
}

fn quoted(text: &str) -> Vec<String> {
    text.split('"')
        .skip(1)
        .step_by(2)
        .map(str::to_string)
        .collect()
}

fn when(run_if: &str) -> When {
    let condition = run_if
        .trim()
        .trim_start_matches("{{")
        .trim_end_matches("}}")
        .trim();
    match condition {
        "" | "true" | ".IsCI" => return When::Always,
        "false" | "not .IsCI" => return When::Never,
        _ => {}
    }
    if condition.contains("IsBuildFailed") && !condition.contains("not") {
        return When::Never;
    }
    if condition == "not .IsBuildFailed" {
        return When::Always;
    }
    let words = quoted(condition);
    let simple = !condition.contains(" and ") && !condition.contains(" or ");
    let negated = condition.starts_with("not ");
    let call = condition.trim_start_matches("not ").trim_start_matches('(');
    let [name, value] = words.as_slice() else {
        return When::Unknown(condition.to_string());
    };
    if simple && call.starts_with("getenv ") {
        let equal = condition.contains("| eq ");
        if equal || condition.contains("| ne ") {
            let test = match (equal != negated, value.is_empty()) {
                (true, true) => format!("[ -z \"${name}\" ]"),
                (false, true) => format!("[ -n \"${name}\" ]"),
                (true, false) => format!("[ \"${name}\" = \"{value}\" ]"),
                (false, false) => format!("[ \"${name}\" != \"{value}\" ]"),
            };
            return When::Test(test);
        }
    }
    if simple && call.starts_with("enveq ") {
        let op = if negated { "!=" } else { "=" };
        return When::Test(format!("[ \"${name}\" {op} \"{value}\" ]"));
    }
    When::Unknown(condition.to_string())
}

/// `envman add` lines as lines that write the file later steps read.
fn envman(script: &str) -> String {
    let mut out = Vec::new();
    for line in script.lines() {
        let trimmed = line.trim();
        let indent = &line[..line.len() - line.trim_start().len()];
        let Some(at) = trimmed.find("envman add ") else {
            out.push(line.to_string());
            continue;
        };
        let call = &trimmed[at..];
        let Some(key) = call
            .split_once("--key ")
            .and_then(|(_, rest)| rest.split_whitespace().next())
            .map(|key| key.trim_matches(|c| c == '"' || c == '\''))
        else {
            out.push(line.to_string());
            continue;
        };
        let before = trimmed[..at].trim().trim_end_matches('|').trim();
        let value = if let Some((_, rest)) = call.split_once("--value ") {
            let rest = rest.trim();
            let single = rest.starts_with('\'') && rest.ends_with('\'') && rest.len() > 1;
            let inner =
                if (rest.starts_with('"') && rest.ends_with('"') && rest.len() > 1) || single {
                    &rest[1..rest.len() - 1]
                } else {
                    rest
                };
            if !before.is_empty() || call.contains("--valuefile") {
                out.push(line.to_string());
                continue;
            }
            if single {
                inner.replace('$', "\\$")
            } else {
                inner.to_string()
            }
        } else if !before.is_empty() && trimmed[..at].trim().ends_with('|') {
            format!("$({before})")
        } else {
            out.push(line.to_string());
            continue;
        };
        out.push(format!(
            "{indent}echo \"{key}=\\\"{value}\\\"\" >> \"${ENVMAN}\""
        ));
    }
    out.join("\n")
}

/// What one workflow's steps asked for besides commands.
#[derive(Default)]
struct Effects {
    signing: BTreeSet<Platform>,
    play: Option<Play>,
    app_store: Option<AppStore>,
    artifacts: Vec<String>,
    unknown: BTreeSet<String>,
}

struct Reader<'a> {
    root: &'a Value,
    notes: &'a mut Notes,
    flow: String,
    /// The folder the next steps run in, set by `change-workdir`.
    dir: Option<String>,
    env: BTreeMap<String, String>,
    effects: Effects,
    flutter: Option<String>,
    out: Vec<RawStep>,
}

impl Reader<'_> {
    fn check(&mut self, text: impl Into<String>) {
        let flow = self.flow.clone();
        self.notes.add(NoteKind::Check, Some(&flow), text);
    }

    fn dropped(&mut self, text: impl Into<String>) {
        let flow = self.flow.clone();
        self.notes.add(NoteKind::Dropped, Some(&flow), text);
    }

    /// A value with the variables the file itself sets filled in.
    fn resolve(&self, value: &str) -> String {
        let mut out = value.trim().to_string();
        for _ in 0..4 {
            let Some(start) = out.find('$') else { break };
            let rest = &out[start + 1..];
            let (name, len) = if let Some(inner) = rest.strip_prefix('{') {
                match inner.find('}') {
                    Some(end) => (&inner[..end], end + 3),
                    None => break,
                }
            } else {
                let end = rest
                    .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
                    .unwrap_or(rest.len());
                (&rest[..end], end + 1)
            };
            let Some(known) = self.env.get(name).filter(|known| !known.contains('$')) else {
                break;
            };
            out = format!("{}{}{}", &out[..start], known, &out[start + len..]);
        }
        out
    }

    /// A folder input as a path from the repository root.
    fn folder(&self, value: Option<&String>) -> Option<String> {
        let resolved = self.resolve(value.map(String::as_str).unwrap_or_default());
        let dir = resolved
            .trim_start_matches("$BITRISE_SOURCE_DIR")
            .trim_start_matches("${BITRISE_SOURCE_DIR}")
            .trim_start_matches("./")
            .trim_matches('/');
        if dir.is_empty() || dir == "." {
            self.dir.clone()
        } else {
            Some(dir.to_string())
        }
    }

    fn push(&mut self, name: &str, script: String, dir: Option<String>) -> &mut RawStep {
        self.out.push(RawStep {
            name: name.to_string(),
            script,
            dir: dir.or_else(|| self.dir.clone()),
            ..RawStep::default()
        });
        let last = self.out.len() - 1;
        &mut self.out[last]
    }

    fn steps(&mut self, list: Option<&Value>, depth: usize) {
        for step in list.map(items).unwrap_or_default() {
            for (key, config) in entries(step) {
                if key == "with" {
                    if get(config, "container").is_some() || get(config, "services").is_some() {
                        self.check("Some steps ran inside a container. On Oore they run on the runner itself, so it needs the tools the container had.");
                    }
                    self.steps(get(config, "steps"), depth);
                    continue;
                }
                let id = step_id(&key);
                if let Some(bundle) = id.strip_prefix("bundle::") {
                    if depth < 8 {
                        let bundle = path(self.root, &["step_bundles", bundle]);
                        let saved = self.env.clone();
                        for source in [bundle, Some(config)] {
                            for (name, value) in
                                pairs(source.and_then(|source| get(source, "envs")))
                            {
                                self.env.insert(name, value);
                            }
                            for (name, value) in
                                pairs(source.and_then(|source| get(source, "inputs")))
                            {
                                self.env.insert(name, value);
                            }
                        }
                        self.steps(bundle.and_then(|bundle| get(bundle, "steps")), depth + 1);
                        self.env = saved;
                    }
                    continue;
                }
                self.step(&id, config);
            }
        }
    }

    fn step(&mut self, id: &str, config: &Value) {
        let inputs: BTreeMap<String, String> = pairs(get(config, "inputs")).into_iter().collect();
        let input = |key: &str| {
            inputs
                .get(key)
                .map(|value| value.trim().to_string())
                .filter(|value| !value.is_empty())
        };
        let title = text_at(config, "title");
        let name = |fallback: &str| title.clone().unwrap_or_else(|| fallback.to_string());
        let first = self.out.len();
        let condition = when(&text_at(config, "run_if").unwrap_or_default());
        if let When::Never = condition {
            if !matches!(
                id,
                "slack" | "deploy-to-bitrise-io" | "custom-test-results-export"
            ) {
                self.dropped(format!(
                    "\"{}\" ran only after a failed build, or was switched off. Steps of an Oore build stop at the first failure, so it is left out.",
                    name(id)
                ));
            }
            return;
        }

        match id {
            // What Oore does itself.
            "git-clone"
            | "activate-ssh-key"
            | "authenticate-host-with-netrc"
            | "pull-intermediate-files"
            | "deploy-to-bitrise-io"
            | "bitrise-artifact-deploy"
            | "install-missing-android-tools"
            | "avd-manager"
            | "wait-for-android-emulator"
            | "xcode-start-simulator"
            | "set-env-var"
            | "build-router-start"
            | "build-router-wait"
            | "share-pipeline-variable" => {
                let what = match id {
                    "git-clone" | "activate-ssh-key" | "authenticate-host-with-netrc" => {
                        "the checkout"
                    }
                    "deploy-to-bitrise-io"
                    | "bitrise-artifact-deploy"
                    | "pull-intermediate-files" => {
                        "keeping the built files (Oore keeps what `artifacts` names)"
                    }
                    "install-missing-android-tools" => "Android SDK parts (the runner has them)",
                    "avd-manager" | "wait-for-android-emulator" | "xcode-start-simulator" => {
                        "starting an emulator or simulator (a step with `device` gets one)"
                    }
                    _ => "",
                };
                if what.is_empty() {
                    self.dropped(format!("The step {id} is not carried over. It passed work or values between Bitrise builds; in Oore each workflow is one build."));
                } else {
                    self.notes.add(NoteKind::Builtin, None, what);
                }
            }
            _ if id.contains("cache") => {
                self.notes.add(
                    NoteKind::Builtin,
                    None,
                    "caches (Oore keeps Gradle, CocoaPods and pub caches on the runner)",
                );
            }
            "certificate-and-profile-installer"
            | "ios-auto-provision"
            | "ios-auto-provision-appstoreconnect"
            | "manage-ios-code-signing"
            | "fastlane-match" => {
                self.effects.signing.insert(Platform::Ios);
            }
            "sign-apk" | "android-sign" => {
                self.effects.signing.insert(Platform::Android);
            }

            // Tools and versions.
            "flutter-installer" => {
                let version = input("version").unwrap_or_default();
                if version.chars().next().is_some_and(|c| c.is_ascii_digit()) {
                    self.flutter = Some(version);
                }
                self.notes
                    .add(NoteKind::Builtin, None, "installing Flutter");
            }
            "select-xcode-version"
            | "xcode-select"
            | "set-java-version"
            | "nvm"
            | "install-node"
            | "set-node-version"
            | "asdf-install"
            | "install-flutter-version-manager"
            | "set-ruby-version" => {
                let version = [
                    "version",
                    "set_java_version",
                    "node_version",
                    "xcode_version",
                ]
                .into_iter()
                .find_map(&input)
                .map(|version| format!(" ({version})"))
                .unwrap_or_default();
                let flow = self.flow.clone();
                self.notes.add(
                    NoteKind::Todo,
                    Some(&flow),
                    format!("Install the tool version that the Bitrise step {id}{version} chose on the runner. An Oore build uses what the runner has."),
                );
            }
            "brew-install" => {
                if let Some(packages) = input("packages") {
                    self.push(
                        &name("Install Homebrew packages"),
                        format!("brew install {packages}"),
                        None,
                    );
                }
            }
            "change-workdir" => {
                self.dir = self.folder(inputs.get("path"));
            }

            // Commands.
            "script" | "script-runner" => {
                let Some(content) = input("content") else {
                    return;
                };
                let runner = input("runner_bin").unwrap_or_default();
                let dir = self.folder(inputs.get("working_dir"));
                let script = envman(&content);
                if !runner.is_empty() && !runner.ends_with("bash") && !runner.ends_with("sh") {
                    self.push(&name(""), script, dir).left = Some(format!(
                        "It is written for {runner}, not a shell. Put it in a file and run it with {runner}."
                    ));
                } else {
                    self.push(&name(""), script, dir);
                }
            }
            "yarn" | "npm" | "pnpm" => {
                let command = input("command").unwrap_or_else(|| "install".to_string());
                let args = input("args")
                    .map(|args| format!(" {args}"))
                    .unwrap_or_default();
                let dir = self.folder(inputs.get("workdir"));
                self.push(
                    &name(&format!("{id} {command}")),
                    format!("{id} {command}{args}"),
                    dir,
                );
            }
            "cocoapods-install" => {
                let podfile = self.resolve(&input("podfile_path").unwrap_or_default());
                let dir = podfile
                    .rsplit_once('/')
                    .map(|(dir, _)| dir.to_string())
                    .or_else(|| input("source_root_path"));
                let dir = self.folder(dir.as_ref());
                self.push(&name("Install pods"), "pod install".to_string(), dir);
            }
            "carthage" => {
                let command = input("carthage_command").unwrap_or_else(|| "bootstrap".to_string());
                let options = input("carthage_options")
                    .map(|options| format!(" {options}"))
                    .unwrap_or_default();
                self.push(
                    &name("Carthage"),
                    format!("carthage {command}{options}"),
                    None,
                );
            }
            "swiftlint" | "swiftlint-extended" => {
                let dir = self.folder(inputs.get("linting_path"));
                self.push(&name("SwiftLint"), "swiftlint lint".to_string(), dir);
            }
            "fastlane" => {
                let lane = input("lane").unwrap_or_default();
                let dir = self.folder(inputs.get("work_dir"));
                let bundler =
                    self.env.contains_key("GEMFILE_PATH") || input("gemfile_path").is_some();
                let command = if bundler {
                    "bundle exec fastlane"
                } else {
                    "fastlane"
                };
                self.push(
                    &name(&format!("fastlane {lane}")),
                    format!("{command} {lane}").trim().to_string(),
                    dir,
                );
            }
            "flutter-analyze" => {
                let dir = self.folder(inputs.get("project_location"));
                let args = input("additional_params")
                    .map(|args| format!(" {args}"))
                    .unwrap_or_default();
                self.push(&name("Analyze"), format!("flutter analyze{args}"), dir);
            }
            "flutter-test" => {
                let dir = self.folder(inputs.get("project_location"));
                let args = input("additional_params")
                    .map(|args| format!(" {args}"))
                    .unwrap_or_default();
                self.push(&name("Test"), format!("flutter test{args}"), dir);
            }
            "flutter" => {
                let dir = self.folder(inputs.get("working_dir"));
                let commands: Vec<String> = input("commands")
                    .unwrap_or_default()
                    .split('|')
                    .map(str::trim)
                    .filter(|command| !command.is_empty())
                    .map(|command| format!("flutter {command}"))
                    .collect();
                if !commands.is_empty() {
                    self.push(&name("Flutter"), commands.join("\n"), dir);
                }
            }
            "flutter-build" => self.flutter_build(&inputs, &name("")),
            "android-build"
            | "gradle-runner"
            | "android-lint"
            | "android-unit-test"
            | "android-detekt"
            | "android-instrumented-test"
            | "android-build-for-ui-testing" => self.gradle(id, &inputs, title.as_deref()),
            "virtual-device-testing-for-android" | "virtual-device-testing-for-ios" => {
                self.dropped("Tests on Firebase Test Lab are not carried over. A step with `device` runs tests on an emulator or simulator of the runner.");
            }
            "change-android-versioncode-and-versionname" => {
                self.check("Bitrise wrote the version code into build.gradle. Oore gives every build $OORE_VERSION_CODE and $OORE_VERSION_NAME: read them in build.gradle, or pass them to Gradle in the build command.");
            }
            "set-xcode-build-number" | "set-ios-version" => {
                self.xcode_version(&inputs, &name("Set the build number"))
            }
            "xcode-archive" => self.xcode_archive(&inputs, &name("")),
            "xcode-test"
            | "xcode-build-for-test"
            | "xcode-test-without-building"
            | "xcode-build-for-simulator"
            | "xcode-analyze" => self.xcodebuild(id, &inputs, title.as_deref()),

            // Uploads and messages.
            "google-play-deploy" => {
                let track = self.resolve(&input("track").unwrap_or_else(|| "internal".to_string()));
                let fraction =
                    input("user_fraction").and_then(|fraction| fraction.parse::<f64>().ok());
                self.effects.play = Some(Play {
                    track: stores::play_track(&track),
                    rollout: fraction.filter(|fraction| *fraction > 0.0 && *fraction < 1.0),
                    draft: (input("status").as_deref() == Some("draft")).then_some(true),
                    in_app_update_priority: input("update_priority")
                        .and_then(|priority| priority.parse::<u8>().ok())
                        .filter(|priority| *priority <= 5),
                    listing_dir: None,
                });
            }
            "deploy-to-itunesconnect-application-loader"
            | "deploy-to-itunesconnect-deliver"
            | "appstore-deliver" => {
                let review = input("submit_for_review").as_deref() == Some("yes");
                self.effects.app_store = Some(AppStore {
                    app_store: review,
                    submit_for_review: review.then_some(true),
                    ..AppStore::default()
                });
            }
            "slack"
            | "email-with-mailgun"
            | "microsoft-teams-integration"
            | "send-microsoft-teams-message"
            | "telegram-notify"
            | "discord-message"
            | "google-chat-message" => {
                self.notes.add(
                    NoteKind::Dropped,
                    None,
                    "Build messages sent by a step (Slack and the like) are not in the file. Set them once for the app in Oore (oore docs notifications).",
                );
            }
            "github-status" | "comment-on-github-pull-request" | "set-git-commit-status" => {
                self.notes
                    .add(NoteKind::Builtin, None, "the build status on the commit");
            }
            "firebase-app-distribution"
            | "appcenter-deploy-android"
            | "appcenter-deploy-ios"
            | "testfairy-deploy"
            | "testfairy-deploy-android"
            | "browserstack-upload"
            | "deploygate--upload-app-bitrise-step" => {
                self.dropped(format!(
                    "The upload by the step {id} is not carried over. Oore gives testers install links itself (oore docs testers). To keep the other service, add a step that runs its command line tool."
                ));
            }
            "custom-test-results-export"
            | "deploy-to-bitrise-io-test-reports"
            | "codecov"
            | "xcparse" => {
                self.dropped(format!(
                    "The step {id} sent test results or coverage elsewhere. Gradle, Jest and Flutter results show in Oore by themselves, and `reports.tests` names any other results file; coverage needs your own command."
                ));
            }
            _ => {
                self.effects.unknown.insert(id.to_string());
                let detail: Vec<String> = inputs
                    .iter()
                    .filter(|(_, value)| !value.trim().is_empty() && !value.contains('\n'))
                    .map(|(key, value)| format!("{key}: {value}"))
                    .collect();
                self.out.push(RawStep {
                    name: name(id),
                    script: if detail.is_empty() {
                        id.to_string()
                    } else {
                        detail.join("\n")
                    },
                    left: Some(format!(
                        "The Bitrise step {id} has no twin here. Write the command it ran."
                    )),
                    ..RawStep::default()
                });
            }
        }

        let skippable = bool_at(config, "is_skippable") == Some(true);
        for step in &mut self.out[first..] {
            step.ignore_failure |= skippable;
            match &condition {
                When::Test(test) if step.left.is_none() => {
                    let body: Vec<String> = step
                        .script
                        .lines()
                        .map(|line| format!("  {line}"))
                        .collect();
                    step.script = format!("if {test}; then\n{}\nfi", body.join("\n"));
                }
                When::Unknown(text) if step.left.is_none() => {
                    step.left = Some(format!(
                        "It ran only when `{text}`, which Oore cannot tell. Keep it as a step if it should always run."
                    ));
                }
                _ => {}
            }
        }
    }

    fn flutter_build(&mut self, inputs: &BTreeMap<String, String>, title: &str) {
        let input = |key: &str, default: &str| {
            inputs
                .get(key)
                .map(|value| value.trim().to_string())
                .unwrap_or_else(|| default.to_string())
        };
        let dir = self.folder(inputs.get("project_location"));
        let platform = self.resolve(&input("platform", "both"));
        let mut lines = Vec::new();
        if platform != "ios" {
            let kind = match self.resolve(&input("android_output_type", "apk")).as_str() {
                "appbundle" => "appbundle",
                _ => "apk",
            };
            lines.push(
                format!(
                    "flutter build {kind} {}",
                    input("android_additional_params", "--release")
                )
                .trim()
                .to_string(),
            );
        }
        if platform != "android" {
            let params = input("ios_additional_params", "--release");
            let params = crate::shell::strip_flag(&params, "--no-codesign");
            lines.push(format!("flutter build ipa {params}").trim().to_string());
        }
        let name = if title.is_empty() { "Build" } else { title };
        self.push(name, lines.join("\n"), dir);
    }

    fn gradle(&mut self, id: &str, inputs: &BTreeMap<String, String>, title: Option<&str>) {
        let input = |key: &str| {
            inputs
                .get(key)
                .map(|value| self.resolve(value))
                .filter(|value| !value.is_empty())
        };
        let wrapper = input("gradlew_path").unwrap_or_else(|| "./gradlew".to_string());
        let (dir, wrapper) = match wrapper.trim_start_matches("./").rsplit_once('/') {
            Some((dir, _)) if !wrapper.starts_with('$') => {
                (Some(dir.to_string()), "./gradlew".to_string())
            }
            _ if wrapper.starts_with('$') => (None, wrapper.clone()),
            _ => (None, "./gradlew".to_string()),
        };
        let dir = self.folder(inputs.get("project_location")).or(dir);
        let module = input("module")
            .map(|module| format!(":{}:", module.trim_matches(':')))
            .unwrap_or_default();
        let variants: Vec<String> = input("variant")
            .unwrap_or_default()
            .split(['\n', ','])
            .map(|variant| capital(variant.trim()))
            .collect();
        let tasks = |before: &str, after: &str| -> String {
            variants
                .iter()
                .map(|variant| format!("{module}{before}{variant}{after}"))
                .collect::<Vec<_>>()
                .join(" ")
        };
        let args = input("arguments")
            .map(|args| format!(" {args}"))
            .unwrap_or_default();
        let (name, command, builds) = match id {
            "android-build" => {
                let task = if input("build_type").as_deref() == Some("aab") {
                    "bundle"
                } else {
                    "assemble"
                };
                (
                    "Build",
                    format!("{wrapper} {}{args}", tasks(task, "")),
                    true,
                )
            }
            "gradle-runner" => {
                let task = input("gradle_task").unwrap_or_else(|| "assembleRelease".to_string());
                let file = input("gradle_file")
                    .map(|file| format!(" --build-file {file}"))
                    .unwrap_or_default();
                let options = input("gradle_options")
                    .map(|options| format!(" {options}"))
                    .unwrap_or_default();
                ("Gradle", format!("{wrapper}{file} {task}{options}"), false)
            }
            "android-lint" => (
                "Lint",
                format!("{wrapper} {}{args}", tasks("lint", "")),
                false,
            ),
            "android-unit-test" => (
                "Unit tests",
                format!("{wrapper} {}{args}", tasks("test", "UnitTest")),
                false,
            ),
            "android-detekt" => ("Detekt", format!("{wrapper} {module}detekt{args}"), false),
            _ => {
                let script = format!("{wrapper} {}{args}", tasks("connected", "AndroidTest"));
                let step = self.push(title.unwrap_or("Tests on an emulator"), script, dir);
                step.device = Some("android".to_string());
                return;
            }
        };
        let step = self.push(title.unwrap_or(name), command, dir);
        if builds {
            step.builds = vec![Platform::Android];
        }
    }

    /// `-workspace` or `-project` with the scheme, from a step's inputs.
    fn xcode_target(&self, inputs: &BTreeMap<String, String>) -> String {
        let project = inputs
            .get("project_path")
            .map(|value| self.resolve(value))
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| self.resolve("$BITRISE_PROJECT_PATH"));
        let scheme = inputs
            .get("scheme")
            .map(|value| self.resolve(value))
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| self.resolve("$BITRISE_SCHEME"));
        let kind = if project.ends_with(".xcworkspace") {
            "-workspace".to_string()
        } else if project.contains('$') {
            format!(
                "$(case \"{project}\" in *.xcworkspace) echo -workspace;; *) echo -project;; esac)"
            )
        } else {
            "-project".to_string()
        };
        let mut out = format!("{kind} \"{project}\" -scheme \"{scheme}\"");
        if let Some(configuration) = inputs
            .get("configuration")
            .map(|value| self.resolve(value))
            .filter(|value| !value.is_empty())
        {
            out.push_str(&format!(" -configuration \"{configuration}\""));
        }
        out
    }

    fn xcode_archive(&mut self, inputs: &BTreeMap<String, String>, title: &str) {
        let target = self.xcode_target(inputs);
        let input = |key: &str| {
            inputs
                .get(key)
                .map(|value| self.resolve(value))
                .filter(|value| !value.is_empty())
        };
        let method = input("distribution_method")
            .or_else(|| input("export_method"))
            .filter(|method| method != "auto-detect")
            .unwrap_or_else(|| "development".to_string());
        let options = input("xcodebuild_options")
            .map(|options| format!(" {options}"))
            .unwrap_or_default();
        let auto = input("automatic_code_signing").is_some_and(|kind| kind != "off");
        let updates = if auto {
            " -allowProvisioningUpdates"
        } else {
            ""
        };
        let plist = match input("export_options_plist_content") {
            Some(content) => content.trim().to_string(),
            None => {
                let team = input("export_development_team")
                    .map(|team| format!("\n  <key>teamID</key><string>{team}</string>"))
                    .unwrap_or_default();
                format!(
                    "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n<plist version=\"1.0\"><dict>\n  <key>method</key><string>{method}</string>{team}\n</dict></plist>"
                )
            }
        };
        // Two archives in one workflow must not write over each other.
        let app: String = input("scheme")
            .unwrap_or_default()
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
            .collect();
        let app = if app.is_empty() {
            "App".to_string()
        } else {
            app
        };
        let script = format!(
            "mkdir -p {XCODE_OUT}\nxcodebuild archive {target} -archivePath {XCODE_OUT}/{app}.xcarchive{options}{updates}\ncat > {XCODE_OUT}/ExportOptions.plist <<'PLIST'\n{plist}\nPLIST\nxcodebuild -exportArchive -archivePath {XCODE_OUT}/{app}.xcarchive -exportPath {XCODE_OUT}/ipa -exportOptionsPlist {XCODE_OUT}/ExportOptions.plist{updates}"
        );
        let base = self
            .dir
            .clone()
            .map(|dir| format!("{dir}/"))
            .unwrap_or_default();
        self.effects
            .artifacts
            .push(format!("{base}{XCODE_OUT}/ipa/*.ipa"));
        let name = if title.is_empty() { "Archive" } else { title };
        self.push(name, script, None).builds = vec![Platform::Ios];
        self.check(format!(
            "The Bitrise step xcode-archive became two xcodebuild commands that export for \"{method}\". Check the export options they write."
        ));
    }

    fn xcodebuild(&mut self, id: &str, inputs: &BTreeMap<String, String>, title: Option<&str>) {
        let target = self.xcode_target(inputs);
        let options = inputs
            .get("xcodebuild_options")
            .map(|options| options.trim().to_string())
            .filter(|options| !options.is_empty())
            .map(|options| format!(" {options}"))
            .unwrap_or_default();
        let plan = inputs
            .get("test_plan")
            .map(|plan| self.resolve(plan))
            .filter(|plan| !plan.is_empty())
            .map(|plan| format!(" -testPlan \"{plan}\""))
            .unwrap_or_default();
        let (name, action, device) = match id {
            "xcode-test" => ("Tests", "test", true),
            "xcode-test-without-building" => ("Tests", "test-without-building", true),
            "xcode-build-for-test" => ("Build for testing", "build-for-testing", true),
            "xcode-analyze" => ("Analyze", "analyze", false),
            _ => ("Build for the simulator", "build", true),
        };
        let destination = if device {
            " -destination \"id=$OORE_DEVICE_ID\""
        } else {
            ""
        };
        let step = self.push(
            title.unwrap_or(name),
            format!("xcodebuild {action} {target}{plan}{destination}{options}"),
            None,
        );
        if device {
            step.device = Some("ios".to_string());
        }
    }

    fn xcode_version(&mut self, inputs: &BTreeMap<String, String>, title: &str) {
        let Some(plist) = inputs
            .get("plist_path")
            .map(|value| self.resolve(value))
            .filter(|value| !value.is_empty())
        else {
            self.push(
                title,
                "agvtool new-version -all \"$BUILD_NUMBER\"".to_string(),
                None,
            );
            return;
        };
        let number = inputs
            .get("build_version")
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| "$BITRISE_BUILD_NUMBER".to_string());
        let number = match inputs
            .get("build_version_offset")
            .map(|offset| offset.trim())
            .filter(|offset| !offset.is_empty() && *offset != "0")
        {
            Some(offset) => format!("$(({} + {offset}))", number.trim_start_matches('$')),
            None => number,
        };
        let mut lines = vec![format!(
            "/usr/libexec/PlistBuddy -c \"Set :CFBundleVersion {number}\" \"{plist}\""
        )];
        if let Some(short) = inputs
            .get("build_short_version_string")
            .map(|value| value.trim())
            .filter(|value| !value.is_empty())
        {
            lines.push(format!(
                "/usr/libexec/PlistBuddy -c \"Set :CFBundleShortVersionString {short}\" \"{plist}\""
            ));
        }
        self.push(title, lines.join("\n"), None);
    }
}

/// The workflows a workflow runs before and after itself, in run order.
fn chain<'a>(root: &'a Value, name: &str, depth: usize, out: &mut Vec<(String, &'a Value)>) {
    let Some(workflow) = path(root, &["workflows", name]) else {
        return;
    };
    if depth > 8 || out.iter().filter(|(seen, _)| seen == name).count() > 3 {
        return;
    }
    for before in texts_at(workflow, "before_run") {
        chain(root, &before, depth + 1, out);
    }
    out.push((name.to_string(), workflow));
    for after in texts_at(workflow, "after_run") {
        chain(root, &after, depth + 1, out);
    }
}

/// The workflows a pipeline runs, through its stages or its graph.
fn pipeline_workflows(root: &Value, pipeline: &str) -> Vec<String> {
    let Some(pipeline) = path(root, &["pipelines", pipeline]) else {
        return Vec::new();
    };
    let mut out: Vec<String> = get(pipeline, "workflows")
        .map(entries)
        .unwrap_or_default()
        .into_iter()
        .map(|(name, config)| text_at(config, "uses").unwrap_or(name))
        .collect();
    for stage in get(pipeline, "stages").map(items).unwrap_or_default() {
        for (stage_name, inline) in entries(stage) {
            let stage = path(root, &["stages", &stage_name]).unwrap_or(inline);
            for workflow in get(stage, "workflows").map(items).unwrap_or_default() {
                out.extend(entries(workflow).into_iter().map(|(name, _)| name));
            }
        }
    }
    out
}

/// One line of the trigger map, or one entry of a `triggers` block.
#[derive(Default)]
struct Trigger {
    push: Option<String>,
    pull_request: Option<String>,
    by_source: bool,
    tag: Option<String>,
}

fn glob(value: Option<&Value>) -> Option<String> {
    let value = value?;
    text(value)
        .or_else(|| text_at(value, "pattern"))
        .or_else(|| text_at(value, "regex").map(|_| "*".to_string()))
}

fn triggers(root: &Value) -> BTreeMap<String, Vec<Trigger>> {
    let mut out: BTreeMap<String, Vec<Trigger>> = BTreeMap::new();
    for item in get(root, "trigger_map").map(items).unwrap_or_default() {
        if bool_at(item, "enabled") == Some(false) {
            continue;
        }
        let targets = match (text_at(item, "workflow"), text_at(item, "pipeline")) {
            (Some(workflow), _) => vec![workflow],
            (None, Some(pipeline)) => pipeline_workflows(root, &pipeline),
            _ => continue,
        };
        for target in targets {
            let source = glob(get(item, "pull_request_source_branch"));
            let into = glob(get(item, "pull_request_target_branch"));
            out.entry(target).or_default().push(Trigger {
                push: glob(get(item, "push_branch")),
                by_source: source.as_deref().is_some_and(|glob| glob != "*") && into.is_none(),
                pull_request: into.or(source.map(|_| "*".to_string())),
                tag: glob(get(item, "tag")),
            });
        }
    }
    let mut own = |name: &str, block: &Value| {
        if bool_at(block, "enabled") == Some(false) {
            return;
        }
        let list = out.entry(name.to_string()).or_default();
        for item in get(block, "push").map(items).unwrap_or_default() {
            if bool_at(item, "enabled") != Some(false) {
                list.push(Trigger {
                    push: Some(glob(get(item, "branch")).unwrap_or_else(|| "*".to_string())),
                    ..Trigger::default()
                });
            }
        }
        for item in get(block, "pull_request").map(items).unwrap_or_default() {
            if bool_at(item, "enabled") != Some(false) {
                let source = glob(get(item, "source_branch"));
                list.push(Trigger {
                    by_source: source.as_deref().is_some_and(|glob| glob != "*")
                        && get(item, "target_branch").is_none(),
                    pull_request: Some(
                        glob(get(item, "target_branch")).unwrap_or_else(|| "*".to_string()),
                    ),
                    ..Trigger::default()
                });
            }
        }
        for item in get(block, "tag").map(items).unwrap_or_default() {
            if bool_at(item, "enabled") != Some(false) {
                list.push(Trigger {
                    tag: Some(glob(get(item, "name")).unwrap_or_else(|| "*".to_string())),
                    ..Trigger::default()
                });
            }
        }
    };
    for (name, workflow) in get(root, "workflows").map(entries).unwrap_or_default() {
        if let Some(block) = get(workflow, "triggers") {
            own(&name, block);
        }
    }
    for (name, pipeline) in get(root, "pipelines").map(entries).unwrap_or_default() {
        if let Some(block) = get(pipeline, "triggers") {
            for workflow in pipeline_workflows(root, &name) {
                own(&workflow, block);
            }
        }
    }
    out
}

fn set_triggers(flow: &mut Flow, list: &[Trigger], notes: &mut Notes) {
    let name = flow.name.clone();
    let mut negated = false;
    let mut add = |slot: &mut Option<Vec<String>>, glob: &str| {
        if glob.starts_with('!') {
            negated = true;
            return;
        }
        match slot {
            // An empty list already stands for every branch.
            Some(all) if all.is_empty() => {}
            _ if glob == "*" || glob == "**" => *slot = Some(Vec::new()),
            Some(some) => {
                if !some.iter().any(|known| known == glob) {
                    some.push(glob.to_string());
                }
            }
            None => *slot = Some(vec![glob.to_string()]),
        }
    };
    let mut by_source = false;
    for trigger in list {
        if let Some(glob) = &trigger.push {
            add(&mut flow.on.push, glob);
        }
        if let Some(glob) = &trigger.pull_request {
            by_source |= trigger.by_source;
            add(
                &mut flow.on.pull_request,
                if trigger.by_source { "*" } else { glob },
            );
        }
        if let Some(tag) = &trigger.tag
            && !tag.starts_with('!')
            && !flow.on.tags.contains(tag)
        {
            flow.on.tags.push(tag.clone());
        }
    }
    if by_source {
        notes.add(
            NoteKind::Check,
            Some(&name),
            "Bitrise matched pull requests by the branch they come from. Oore matches the branch they go into, so every pull request builds. Narrow `on.pull_request.branches` if you want.",
        );
    }
    if negated {
        notes.add(
            NoteKind::Dropped,
            Some(&name),
            "Branches it left out (patterns that start with !) are not carried over. Oore's `on` lists the branches that build.",
        );
    }
}

/// The workflows of `bitrise.yml`.
pub fn import(repo: &Repo, notes: &mut Notes) -> Result<(Vec<Flow>, Vec<String>), String> {
    let raw = repo.get(FILE).ok_or_else(|| format!("no {FILE}"))?;
    let mut root =
        crate::yaml::parse(raw).map_err(|error| format!("{FILE} is not valid YAML: {error}"))?;
    let mut read = vec![FILE.to_string()];
    let mut missing = Vec::new();
    for include in included(raw) {
        match repo.get(&include).map(crate::yaml::parse) {
            Some(Ok(other)) => {
                merge(&mut root, &other);
                read.push(include);
            }
            _ => missing.push(include),
        }
    }
    let remote = get(&root, "include")
        .map(items)
        .unwrap_or_default()
        .into_iter()
        .filter(|item| get(item, "repository").is_some())
        .count();
    if remote > 0 || !missing.is_empty() {
        notes.add(
            NoteKind::Check,
            None,
            format!(
                "{FILE} includes files that were not read ({}). What they define is missing here.",
                if missing.is_empty() {
                    "from other repositories".to_string()
                } else {
                    missing.join(", ")
                }
            ),
        );
    }
    let root = &root;
    let workflows = get(root, "workflows").map(entries).unwrap_or_default();
    if workflows.is_empty() {
        return Err(format!("{FILE} has no workflows"));
    }

    // A workflow that others run before or after themselves is a part,
    // not a build of its own, unless something starts it.
    let triggered = triggers(root);
    let mut parts = BTreeSet::new();
    for (_, workflow) in &workflows {
        parts.extend(texts_at(workflow, "before_run"));
        parts.extend(texts_at(workflow, "after_run"));
    }
    let app_env = pairs(path(root, &["app", "envs"]));
    let default_stack = path(root, &["meta", "bitrise.io", "stack"]).and_then(text);
    let lanes = crate::fastlane::load(repo);

    let mut flows = Vec::new();
    let mut taken = Vec::new();
    let mut tools = BTreeSet::new();
    let mut secrets = BTreeSet::new();
    let mut unknown = BTreeSet::new();
    let mut stacks = BTreeSet::new();
    let mut in_pipelines = false;
    for (id, workflow) in &workflows {
        if id.starts_with('_') || (parts.contains(id) && !triggered.contains_key(id)) {
            continue;
        }
        let key = assemble::workflow_key(id, &taken);
        taken.push(key.clone());
        let mut flow = Flow {
            name: key.clone(),
            title: text_at(workflow, "title")
                .or_else(|| text_at(workflow, "summary"))
                .filter(|title| !title.contains('\n')),
            ..Flow::default()
        };
        let mut whole = Vec::new();
        chain(root, id, 0, &mut whole);
        let mut env: BTreeMap<String, String> = BTreeMap::new();
        let mut set = |flow: &mut Flow, name: &str, value: &str| {
            flow.set_env(name, value);
            env.insert(name.to_string(), value.to_string());
        };
        for (name, value) in &app_env {
            set(&mut flow, name, value);
        }
        for (_, part) in &whole {
            for (name, value) in pairs(get(part, "envs")) {
                set(&mut flow, &name, &value);
            }
        }
        let stack = path(workflow, &["meta", "bitrise.io", "stack"])
            .and_then(text)
            .or_else(|| default_stack.clone());
        match stack.as_deref() {
            Some(stack) if stack.starts_with("linux") || stack.starts_with("ubuntu") => {
                flow.runs_on = Some("linux")
            }
            Some(stack) => {
                flow.runs_on = Some("macos");
                if stack.contains("xcode") {
                    stacks.insert(stack.to_string());
                }
            }
            None => {}
        }
        if let Some(list) = triggered.get(id) {
            set_triggers(&mut flow, list, notes);
        }
        in_pipelines |= get(root, "pipelines")
            .map(entries)
            .unwrap_or_default()
            .iter()
            .any(|(pipeline, _)| pipeline_workflows(root, pipeline).contains(id));

        let mut reader = Reader {
            root,
            notes,
            flow: key,
            dir: None,
            env,
            effects: Effects::default(),
            flutter: None,
            out: Vec::new(),
        };
        for (_, part) in &whole {
            reader.steps(get(part, "steps"), 0);
        }
        let Reader {
            effects,
            flutter,
            out,
            ..
        } = reader;
        flow.flutter = flutter;
        unknown.extend(effects.unknown.iter().cloned());

        let mut lane_effects = crate::fastlane::Effects::default();
        let steps = crate::fastlane::expand(out, &lanes, &mut lane_effects);
        let mut seen = assemble::add_steps(&mut flow, steps, &DIALECT, notes);
        tools.extend(seen.tools.iter().copied());
        assemble::add_artifacts(&mut flow, &effects.artifacts, notes);
        assemble::default_artifacts(&mut flow);
        if let Some(play) = effects.play {
            stores::set_play(&mut flow, play, notes);
        }
        if let Some(store) = effects.app_store {
            stores::set_app_store(&mut flow, store, notes);
        }
        seen.signing.extend(effects.signing.iter().copied());
        seen.signing.extend(lane_effects.apply(&mut flow, notes));
        secrets.extend(
            lane_effects
                .env
                .iter()
                .filter(|name| !foreign(name))
                .cloned(),
        );
        stores::finish_signing(&mut flow, &seen.signing, notes);
        secrets.extend(assemble::add_secrets(&mut flow, &DIALECT, &seen));
        if flow.targets.is_empty() && flow.steps().next().is_none() {
            notes.add(
                NoteKind::Dropped,
                Some(&flow.name),
                "Nothing in it can run on Oore, so it is left out.",
            );
            continue;
        }
        if flow.target(Platform::Ios).is_some() || flow.target(Platform::Macos).is_some() {
            flow.runs_on = Some("macos");
        }
        flows.push(flow);
    }
    if !unknown.is_empty() {
        let names: Vec<&str> = unknown.iter().map(String::as_str).collect();
        notes.add(
            NoteKind::Todo,
            None,
            format!(
                "Write commands for the Bitrise steps that have no twin: {}. Each is in the file as a comment where it ran.",
                assemble::join_and(&names)
            ),
        );
    }
    if !stacks.is_empty() {
        let names: Vec<&str> = stacks.iter().map(String::as_str).collect();
        notes.add(
            NoteKind::Check,
            None,
            format!(
                "Bitrise built on {}. An Oore build uses the Xcode the runner has, so install that version there.",
                assemble::join_and(&names)
            ),
        );
    }
    if in_pipelines {
        notes.add(
            NoteKind::Check,
            None,
            "Bitrise pipelines ran several workflows for one push and passed files between them. Here each workflow is a build of its own, started by the same pushes.",
        );
    }
    stores::note_secrets(&secrets, &BTreeSet::new(), notes);
    assemble::note_tools(&tools, notes);
    read.extend(lanes.into_iter().map(|file| file.path));
    Ok((flows, read))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn step_ids_lose_version_and_library() {
        assert_eq!(step_id("script@1"), "script");
        assert_eq!(
            step_id("https://github.com/bitrise-io/bitrise-steplib.git::xcode-archive@5.1"),
            "xcode-archive"
        );
        assert_eq!(step_id("bundle::run_tests"), "bundle::run_tests");
    }

    #[test]
    fn run_if_becomes_a_shell_test() {
        assert!(matches!(when(".IsCI"), When::Always));
        assert!(matches!(when(".IsBuildFailed"), When::Never));
        assert!(
            matches!(when("{{getenv \"KEY\" | ne \"\"}}"), When::Test(test) if test == "[ -n \"$KEY\" ]")
        );
        assert!(
            matches!(when("{{enveq \"KIND\" \"release\"}}"), When::Test(test) if test == "[ \"$KIND\" = \"release\" ]")
        );
        assert!(matches!(when(".IsPR"), When::Unknown(_)));
    }

    #[test]
    fn envman_lines_write_the_shared_file() {
        let script = envman(
            "envman add --key APP_VERSION --value \"$version\"\ngit describe | envman add --key TAG",
        );
        assert_eq!(
            script,
            "echo \"APP_VERSION=\\\"$version\\\"\" >> \"$OORE_BITRISE_ENV\"\necho \"TAG=\\\"$(git describe)\\\"\" >> \"$OORE_BITRISE_ENV\""
        );
    }

    fn imported(yaml: &str) -> crate::Imported {
        let mut repo = Repo::default();
        repo.add(FILE, yaml);
        crate::import(&repo, None).expect("imports")
    }

    #[test]
    fn android_workflow_builds_signs_and_uploads() {
        let result = imported(
            "format_version: '11'\ntrigger_map:\n- push_branch: main\n  workflow: deploy\napp:\n  envs:\n  - MODULE: app\nmeta:\n  bitrise.io:\n    stack: linux-docker-android-22.04\nworkflows:\n  deploy:\n    steps:\n    - git-clone@8: {}\n    - android-unit-test@1:\n        inputs:\n        - module: $MODULE\n        - variant: release\n    - android-build@1:\n        inputs:\n        - module: $MODULE\n        - build_type: aab\n        - variant: release\n    - sign-apk@1: {}\n    - google-play-deploy@3:\n        inputs:\n        - track: beta\n",
        );
        assert!(
            result.yaml.contains("./gradlew :app:testReleaseUnitTest"),
            "{}",
            result.yaml
        );
        assert!(
            result.yaml.contains("./gradlew :app:bundleRelease"),
            "{}",
            result.yaml
        );
        assert!(result.yaml.contains("track: open"), "{}", result.yaml);
        assert!(
            result.yaml.contains("android: upload-key"),
            "{}",
            result.yaml
        );
        assert!(result.yaml.contains("runs_on: linux"), "{}", result.yaml);
        assert!(result.yaml.contains("branches: [main]"), "{}", result.yaml);
    }

    #[test]
    fn parts_join_the_workflow_that_runs_them() {
        let result = imported(
            "workflows:\n  _setup:\n    steps:\n    - script@1:\n        title: Install\n        inputs:\n        - content: yarn install\n  release:\n    before_run:\n    - _setup\n    steps:\n    - flutter-build@0:\n        inputs:\n        - platform: android\n        - android_output_type: appbundle\n    - unheard-of-step@2:\n        inputs:\n        - token: abc\n",
        );
        assert_eq!(result.flows.len(), 1);
        assert!(result.yaml.contains("yarn install"), "{}", result.yaml);
        assert!(
            result.yaml.contains("flutter build appbundle --release"),
            "{}",
            result.yaml
        );
        assert!(
            result
                .notes
                .iter()
                .any(|note| note.text.contains("unheard-of-step"))
        );
    }
}

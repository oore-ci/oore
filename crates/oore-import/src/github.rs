//! Reads GitHub Actions workflows from `.github/workflows`.
//!
//! A job that nothing else waits for becomes a workflow, with the jobs it
//! needs in front of it: on GitHub they ran on separate machines, here they
//! are one build. Actions are not run. The ones that only prepare the
//! machine, sign or upload are read for what they set up; a step that needs
//! something only GitHub knows stays in the file as a comment.

use std::collections::{BTreeMap, BTreeSet};

use serde_yaml::Value;

use crate::assemble::{self, Dialect, ROOT, RawStep};
use crate::expr::{self, Narrow, Place, Scope};
use crate::model::{AppStore, Flow, NoteKind, Notes, Platform, Play, Repo, Source, Triggers};
use crate::stores;
use crate::yaml::{bool_at, entries, get, items, path, text, text_at, texts, texts_at};

pub const DIR: &str = ".github/workflows";
pub const ACTIONS_DIR: &str = ".github/actions";

fn var(name: &str) -> Option<&'static str> {
    Some(match name {
        "GITHUB_SHA" => "$COMMIT_SHA",
        "GITHUB_REF_NAME" | "GITHUB_HEAD_REF" => "$BRANCH",
        "GITHUB_RUN_NUMBER" => "$BUILD_NUMBER",
        "GITHUB_RUN_ID" => "$BUILD_ID",
        "GITHUB_WORKSPACE" => ROOT,
        "RUNNER_TEMP" => "${TMPDIR:-/tmp}",
        // Step outputs and summaries have no reader on Oore.
        "GITHUB_STEP_SUMMARY" | "GITHUB_OUTPUT" => "/dev/null",
        _ => return None,
    })
}

fn foreign(name: &str) -> bool {
    name.starts_with("GITHUB_") || name.starts_with("RUNNER_")
}

pub const DIALECT: Dialect = Dialect {
    source: Source::Github,
    var,
    foreign,
    env_file: Some("GITHUB_ENV"),
};

/// What the jobs of one workflow-to-be add up to.
#[derive(Default)]
struct Collected {
    steps: Vec<RawStep>,
    artifacts: Vec<String>,
    env: Vec<(String, String)>,
    play: Option<Play>,
    app_store: Option<AppStore>,
    signs: BTreeSet<Platform>,
    /// Tool versions GitHub installed for the job, such as `Java 17`.
    pins: BTreeSet<String>,
    unknown: BTreeSet<String>,
    flutter: Option<String>,
    runs_on: Option<&'static str>,
}

struct Reader<'a> {
    repo: &'a Repo,
    notes: &'a mut Notes,
    /// The workflow being written, for notes.
    flow: String,
}

fn glob(pattern: &str) -> String {
    let mut glob = pattern.replace("**", "*");
    while glob.contains("**") {
        glob = glob.replace("**", "*");
    }
    glob
}

fn branch_list(event: &Value, key: &str) -> Vec<String> {
    texts_at(event, key)
        .into_iter()
        .filter(|pattern| !pattern.starts_with('!'))
        .map(|pattern| glob(&pattern))
        .collect()
}

fn triggers(on: Option<&Value>, name: &str, notes: &mut Notes) -> Triggers {
    let mut out = Triggers::default();
    let Some(on) = on else { return out };
    let events: Vec<(String, Value)> = match on {
        Value::String(event) => vec![(event.clone(), Value::Null)],
        Value::Sequence(_) => texts(on)
            .into_iter()
            .map(|event| (event, Value::Null))
            .collect(),
        Value::Mapping(mapping) => mapping
            .iter()
            .filter_map(|(key, value)| Some((text(key)?, value.clone())))
            .collect(),
        _ => Vec::new(),
    };
    for (event, value) in &events {
        match event.as_str() {
            "push" => {
                let branches = branch_list(value, "branches");
                let tags = branch_list(value, "tags");
                if !tags.is_empty() {
                    out.tags = tags;
                }
                if !branches.is_empty() || out.tags.is_empty() {
                    out.push = Some(branches);
                }
                out.paths = texts_at(value, "paths").into_iter().filter(|path| !path.starts_with('!')).collect();
                for key in ["branches-ignore", "paths-ignore", "tags-ignore"] {
                    if get(value, key).is_some() {
                        notes.add(
                            NoteKind::Dropped,
                            Some(name),
                            format!("{key} is not carried over. Oore's `on` lists what starts a build, not what does not."),
                        );
                    }
                }
            }
            "pull_request" | "pull_request_target" => {
                out.pull_request = Some(branch_list(value, "branches"));
                if out.paths.is_empty() {
                    out.paths = texts_at(value, "paths").into_iter().filter(|path| !path.starts_with('!')).collect();
                }
            }
            "release" => {
                if out.tags.is_empty() {
                    out.tags = vec!["*".to_string()];
                }
                notes.add(
                    NoteKind::Check,
                    Some(name),
                    "It started when a GitHub release was published. Here it starts when a tag is pushed.",
                );
            }
            "schedule" => notes.add(
                NoteKind::Dropped,
                Some(name),
                "Its schedule is not in the file. Schedules are a setting of the pipeline, on its Settings tab.",
            ),
            _ => {}
        }
    }
    out
}

fn narrow(on: &mut Triggers, limits: &[Narrow]) {
    for limit in limits {
        match limit {
            Narrow::NoPullRequests => on.pull_request = None,
            Narrow::OnlyPullRequests => {
                on.push = None;
                on.tags.clear();
            }
            Narrow::Manual => *on = Triggers::default(),
            Narrow::Branch(branch) => {
                on.push = Some(vec![branch.clone()]);
                on.pull_request = None;
                on.tags.clear();
            }
            Narrow::Tags => {
                on.push = None;
                on.pull_request = None;
                if on.tags.is_empty() {
                    on.tags = vec!["*".to_string()];
                }
            }
        }
    }
}

fn is_os(value: &str) -> bool {
    let lower = value.to_ascii_lowercase();
    ["macos", "ubuntu", "windows", "linux"]
        .iter()
        .any(|os| lower.contains(os))
}

/// The matrix combinations a job runs with, and what to say about them.
/// GitHub gave each its own machine. Here one machine runs them in turn,
/// so a matrix of machines keeps one, the Mac when there is one.
fn matrix(job: &Value) -> (Vec<BTreeMap<String, String>>, Option<String>) {
    const MOST: usize = 12;
    let Some(matrix) = path(job, &["strategy", "matrix"]).filter(|matrix| matrix.is_mapping())
    else {
        return (vec![BTreeMap::new()], None);
    };
    let mut combos: Vec<BTreeMap<String, String>> = vec![BTreeMap::new()];
    let mut said = Vec::new();
    for (key, value) in entries(matrix) {
        if key == "include" || key == "exclude" {
            continue;
        }
        let values = texts(value);
        if values.is_empty() {
            continue;
        }
        let kept: Vec<String> = if values.iter().all(|value| is_os(value)) {
            let pick = values
                .iter()
                .find(|value| value.contains("macos"))
                .or_else(|| values.iter().find(|value| !value.contains("windows")))
                .unwrap_or(&values[0])
                .clone();
            if values.len() > 1 {
                said.push(format!("of {} it keeps {pick}", values.join(", ")));
            }
            vec![pick]
        } else if combos.len() * values.len() > MOST {
            said.push(format!(
                "of {key} ({}) it keeps {}",
                values.join(", "),
                values[0]
            ));
            vec![values[0].clone()]
        } else {
            if values.len() > 1 {
                said.push(format!(
                    "{key} ({}) runs one after the other",
                    values.join(", ")
                ));
            }
            values
        };
        let mut next = Vec::new();
        for combo in &combos {
            for value in &kept {
                let mut combo = combo.clone();
                combo.insert(key.clone(), value.clone());
                next.push(combo);
            }
        }
        combos = next;
    }
    let include: Vec<BTreeMap<String, String>> = get(matrix, "include")
        .map(items)
        .unwrap_or_default()
        .into_iter()
        .map(|entry| {
            entries(entry)
                .into_iter()
                .filter_map(|(key, value)| Some((key, text(value)?)))
                .collect()
        })
        .collect();
    if combos.len() == 1 && combos[0].is_empty() {
        // Only `include`: each entry is a combination of its own.
        let usable: Vec<BTreeMap<String, String>> = include
            .iter()
            .filter(|entry| {
                !entry
                    .values()
                    .any(|value| value.to_ascii_lowercase().contains("windows"))
            })
            .cloned()
            .collect();
        if usable.len() > 1 {
            said.push(format!(
                "its {} combinations run one after the other",
                usable.len().min(MOST)
            ));
        }
        if !usable.is_empty() {
            combos = usable.into_iter().take(MOST).collect();
        }
    } else {
        for combo in &mut combos {
            let extra = include.iter().find(|entry| {
                entry.iter().any(|(key, _)| combo.contains_key(key))
                    && entry
                        .iter()
                        .all(|(key, value)| combo.get(key).is_none_or(|have| have == value))
            });
            for (key, value) in extra.into_iter().flatten() {
                combo.entry(key.clone()).or_insert_with(|| value.clone());
            }
        }
    }
    (combos, (!said.is_empty()).then(|| said.join("; ")))
}

fn machine(runs_on: &str) -> (Option<&'static str>, Option<&'static str>, bool) {
    let lower = runs_on.to_ascii_lowercase();
    if lower.contains("windows") {
        (None, Some("Windows"), true)
    } else if lower.contains("macos") {
        (Some("macos"), Some("macOS"), false)
    } else if lower.contains("ubuntu") || lower.contains("linux") {
        (Some("linux"), Some("Linux"), false)
    } else {
        (None, None, false)
    }
}

fn with_text(with: Option<&Value>, key: &str, scope: &Scope) -> Option<String> {
    let raw = text_at(with?, key)?;
    expr::fill(&raw, scope, Place::Value)
        .ok()
        .filter(|value| !value.contains("${{"))
}

fn shell_quote(value: &str) -> String {
    format!(
        "\"{}\"",
        value
            .replace('\\', "\\\\")
            .replace('"', "\\\"")
            .replace('`', "\\`")
    )
}

impl Reader<'_> {
    fn add(&mut self, kind: NoteKind, text: impl Into<String>) {
        let flow = self.flow.clone();
        self.notes.add(kind, Some(&flow), text);
    }

    /// Reads an action for what it set up. Actions themselves do not run
    /// on Oore.
    fn action(
        &mut self,
        uses: &str,
        step: &Value,
        scope: &Scope,
        dir: Option<&str>,
        out: &mut Collected,
        depth: usize,
    ) {
        let with = get(step, "with");
        let name = uses.split('@').next().unwrap_or(uses).to_ascii_lowercase();
        let value = |key: &str| with_text(with, key, scope);
        if let Some(local) = uses.strip_prefix("./") {
            let folder = local.trim_end_matches('/');
            let action = ["action.yml", "action.yaml"]
                .iter()
                .find_map(|file| self.repo.get(&format!("{folder}/{file}")))
                .and_then(|raw| crate::yaml::parse(raw).ok());
            match action.as_ref().and_then(|action| {
                path(action, &["runs", "steps"])
                    .cloned()
                    .map(|steps| (action, steps))
            }) {
                Some((action, steps)) if depth < 3 => {
                    let mut inner = scope.clone();
                    inner.inputs.clear();
                    for (key, input) in get(action, "inputs").map(entries).unwrap_or_default() {
                        if let Some(default) = text_at(input, "default") {
                            inner.inputs.insert(key, default);
                        }
                    }
                    for (key, _) in with.map(entries).unwrap_or_default() {
                        if let Some(given) = value(&key) {
                            inner.inputs.insert(key, given);
                        }
                    }
                    self.steps(&steps, &inner, dir, out, depth + 1);
                }
                _ => {
                    out.unknown.insert(uses.to_string());
                }
            }
            return;
        }
        let pin = |out: &mut Collected, title: &str, key: &str| {
            if let Some(version) = value(key) {
                out.pins.insert(format!("{title} {version}"));
            }
        };
        match name.as_str() {
            "actions/checkout" => {
                if value("submodules").is_some_and(|submodules| submodules != "false") {
                    self.add(NoteKind::Check, "The checkout took Git submodules along. Check that the build finds them on Oore.");
                }
                if value("lfs").as_deref() == Some("true") {
                    self.add(NoteKind::Check, "The checkout fetched Git LFS files. Check that the build finds them on Oore.");
                }
                self.notes.add(NoteKind::Builtin, None, "the checkout");
            }
            "actions/cache"
            | "actions/cache/restore"
            | "actions/cache/save"
            | "swatinem/rust-cache"
            | "gradle/actions/setup-gradle"
            | "gradle/wrapper-validation-action"
            | "gradle/actions/wrapper-validation"
            | "burrunan/gradle-cache-action"
            | "c-hive/gradle-cache"
            | "irongut/editrelease" => {
                self.notes.add(
                    NoteKind::Builtin,
                    None,
                    "caches (the runner keeps its Gradle, CocoaPods and pub caches)",
                );
            }
            "actions/download-artifact" => {
                self.notes.add(
                    NoteKind::Builtin,
                    None,
                    "passing files between jobs (they are one build now)",
                );
            }
            "gradle/gradle-build-action" => {
                if let Some(arguments) = value("arguments") {
                    out.steps.push(RawStep {
                        name: text_at(step, "name").unwrap_or_default(),
                        script: format!("./gradlew {arguments}"),
                        dir: value("build-root-directory").or_else(|| dir.map(str::to_string)),
                        ..RawStep::default()
                    });
                }
            }
            "actions/setup-java" => pin(out, "Java", "java-version"),
            "actions/setup-node" => pin(out, "Node.js", "node-version"),
            "actions/setup-python" => pin(out, "Python", "python-version"),
            "actions/setup-go" => pin(out, "Go", "go-version"),
            "actions/setup-dotnet" => pin(out, ".NET", "dotnet-version"),
            "maxim-lobanov/setup-xcode" => pin(out, "Xcode", "xcode-version"),
            "nttld/setup-ndk" => pin(out, "the Android NDK", "ndk-version"),
            "ruby/setup-ruby" => {
                pin(out, "Ruby", "ruby-version");
                if value("bundler-cache").as_deref() == Some("true") {
                    out.steps.push(RawStep {
                        name: "Install gems".to_string(),
                        script: "bundle install".to_string(),
                        dir: value("working-directory").or_else(|| dir.map(str::to_string)),
                        ..RawStep::default()
                    });
                }
            }
            "android-actions/setup-android"
            | "oven-sh/setup-bun"
            | "pnpm/action-setup"
            | "dtolnay/rust-toolchain"
            | "actions-rust-lang/setup-rust-toolchain"
            | "dart-lang/setup-dart"
            | "jdx/mise-action"
            | "expo/expo-github-action"
            | "actions/setup-ruby"
            | "gradle/setup-gradle" => {
                self.notes.add(
                    NoteKind::Builtin,
                    None,
                    "installing tools (the runner keeps its tools between builds)",
                );
            }
            "subosito/flutter-action"
            | "flutter-actions/setup-flutter"
            | "kuhnroyal/flutter-fvm-config-action"
            | "britannio/action-install-flutter" => {
                if let Some(version) = value("flutter-version").or_else(|| value("version"))
                    && version.starts_with(|c: char| c.is_ascii_digit())
                    && !version.contains('x')
                {
                    out.flutter = Some(version);
                }
                self.notes
                    .add(NoteKind::Builtin, None, "installing Flutter");
            }
            "actions/upload-artifact" => {
                for line in text_at(with.unwrap_or(&Value::Null), "path")
                    .unwrap_or_default()
                    .lines()
                {
                    let line = line.trim();
                    if line.is_empty() || line.starts_with('!') {
                        continue;
                    }
                    if let Ok(pattern) = expr::fill(line, scope, Place::Value) {
                        let pattern = match dir {
                            Some(dir) if !pattern.starts_with('/') && !pattern.starts_with('~') => {
                                format!(
                                    "{}/{pattern}",
                                    dir.trim_start_matches("./").trim_end_matches('/')
                                )
                            }
                            _ => pattern,
                        };
                        out.artifacts.push(pattern);
                    }
                }
            }
            "r0adkll/upload-google-play" => {
                out.play = Some(Play {
                    track: stores::play_track(
                        &value("track").unwrap_or_else(|| "production".to_string()),
                    ),
                    rollout: value("userFraction")
                        .and_then(|fraction| fraction.parse().ok())
                        .filter(|fraction: &f64| *fraction > 0.0 && *fraction <= 1.0),
                    draft: (value("status").as_deref() == Some("draft")).then_some(true),
                    in_app_update_priority: value("inAppUpdatePriority")
                        .and_then(|priority| priority.parse().ok())
                        .filter(|priority| *priority <= 5),
                    listing_dir: None,
                });
            }
            "r0adkll/sign-android-release"
            | "ilharp/sign-android-release"
            | "kevin-david/zipalign-sign-android-release"
            | "noriban/sign-android-release"
            | "tiann/zipalign-sign-android-release" => {
                out.signs.insert(Platform::Android);
            }
            "apple-actions/import-codesign-certs"
            | "apple-actions/download-provisioning-profiles" => {
                out.signs.insert(Platform::Ios);
            }
            "timheuer/base64-to-file" => {
                let about = format!("{:?}", with).to_ascii_lowercase();
                if about.contains("keystore") || about.contains("jks") {
                    out.signs.insert(Platform::Android);
                } else if about.contains("p12")
                    || about.contains("provision")
                    || about.contains("certificate")
                {
                    out.signs.insert(Platform::Ios);
                } else {
                    out.unknown
                        .insert(uses.split('@').next().unwrap_or(uses).to_string());
                }
            }
            "apple-actions/upload-testflight-build" => out.app_store = Some(AppStore::default()),
            "softprops/action-gh-release"
            | "ncipollo/release-action"
            | "svenstaro/upload-release-action"
            | "actions/create-release"
            | "actions/upload-release-asset"
            | "marvinpinto/action-automatic-releases" => {
                self.add(NoteKind::Dropped, "It made a GitHub release with the built files. That is not carried over; the files are on the build's page in Oore.");
            }
            "wzieba/firebase-distribution-github-action" => {
                self.add(NoteKind::Dropped, "The upload to Firebase App Distribution is not carried over. Oore gives testers install links itself (oore docs testers).");
            }
            "codecov/codecov-action" | "coverallsapp/github-action" => {
                self.add(NoteKind::Dropped, "The coverage upload is not carried over. Add a step that runs the service's own command line tool.");
            }
            "8398a7/action-slack"
            | "slackapi/slack-github-action"
            | "rtcamp/action-slack-notify"
            | "sarisia/actions-status-discord"
            | "appleboy/telegram-action"
            | "ravsamhq/notify-slack-action" => {
                self.notes.add(NoteKind::Dropped, None, "Build messages sent by an action (Slack and the like) are not in the file. Set them once for the app in Oore (oore docs notifications).");
            }
            "reactivecircus/android-emulator-runner" => {
                let Some(script) = with.and_then(|with| text_at(with, "script")) else {
                    return;
                };
                let device = match value("api-level") {
                    Some(level) if level.chars().all(|c| c.is_ascii_digit()) => {
                        format!("{{ platform: android, os: '{level}' }}")
                    }
                    _ => "android".to_string(),
                };
                match expr::fill(&script, scope, Place::Script) {
                    Ok(script) => out.steps.push(RawStep {
                        name: text_at(step, "name")
                            .unwrap_or_else(|| "Tests on an emulator".to_string()),
                        script,
                        dir: value("working-directory").or_else(|| dir.map(str::to_string)),
                        device: Some(device),
                        ..RawStep::default()
                    }),
                    Err(expr) => out.steps.push(RawStep {
                        name: text_at(step, "name")
                            .unwrap_or_else(|| "Tests on an emulator".to_string()),
                        script,
                        left: Some(format!(
                            "It uses ${{{{ {expr} }}}}, which only GitHub knows."
                        )),
                        ..RawStep::default()
                    }),
                }
            }
            _ => {
                out.unknown
                    .insert(uses.split('@').next().unwrap_or(uses).to_string());
            }
        }
    }

    fn steps(
        &mut self,
        steps: &Value,
        scope: &Scope,
        default_dir: Option<&str>,
        out: &mut Collected,
        depth: usize,
    ) {
        for step in items(steps) {
            let name = text_at(step, "name").unwrap_or_default();
            let mut left = None;
            if let Some(condition) = text_at(step, "if") {
                match expr::holds(&condition, scope) {
                    Some(false) => continue,
                    Some(true) => {}
                    None => {
                        left = Some(format!(
                            "It ran only when {}.",
                            condition.replace('\n', " ")
                        ))
                    }
                }
            }
            let dir = text_at(step, "working-directory")
                .and_then(|dir| expr::fill(&dir, scope, Place::Value).ok())
                .or_else(|| default_dir.map(str::to_string))
                .map(|dir| {
                    dir.trim_start_matches("./")
                        .trim_end_matches('/')
                        .to_string()
                })
                .filter(|dir| !dir.is_empty() && dir != ".");
            if let Some(uses) = text_at(step, "uses") {
                if left.is_none() {
                    self.action(&uses, step, scope, dir.as_deref(), out, depth);
                } else if !uses.to_ascii_lowercase().starts_with("actions/") {
                    out.unknown
                        .insert(uses.split('@').next().unwrap_or(&uses).to_string());
                }
                continue;
            }
            let Some(run) = text_at(step, "run") else {
                continue;
            };
            let mut script = match expr::fill(&run, scope, Place::Script) {
                Ok(script) => script,
                Err(expr) => {
                    left.get_or_insert(format!(
                        "It uses ${{{{ {expr} }}}}, which only GitHub knows."
                    ));
                    run
                }
            };
            if text_at(step, "shell")
                .is_some_and(|shell| matches!(shell.as_str(), "pwsh" | "powershell" | "cmd"))
            {
                left.get_or_insert("It is a PowerShell or cmd script.".to_string());
            }
            // GitHub stops a script at its first failing command. A shell
            // run by Oore goes on and reports only the last one.
            let commands = script
                .lines()
                .filter(|line| !line.trim().is_empty() && !line.trim_start().starts_with('#'))
                .count();
            if commands > 1
                && !script
                    .lines()
                    .any(|line| line.trim_start().starts_with("set -e"))
            {
                script = format!("set -e\n{script}");
            }
            let mut exports = Vec::new();
            for (key, value) in get(step, "env").map(entries).unwrap_or_default() {
                let Some(raw) = text(value) else { continue };
                match expr::fill(&raw, scope, Place::Value) {
                    Ok(value) => exports.push((key, value)),
                    Err(expr) => {
                        left.get_or_insert(format!(
                            "Its variable {key} needs ${{{{ {expr} }}}}, which only GitHub knows."
                        ));
                    }
                }
            }
            if left.is_none() {
                for (key, value) in exports {
                    match out.env.iter().find(|(name, _)| *name == key) {
                        Some((_, have)) if *have == value => {}
                        Some(_) => {
                            script = format!("export {key}={}\n{script}", shell_quote(&value))
                        }
                        None => out.env.push((key, value)),
                    }
                }
            }
            out.steps.push(RawStep {
                name,
                script,
                ignore_failure: bool_at(step, "continue-on-error").unwrap_or(false),
                dir,
                left,
                ..RawStep::default()
            });
        }
    }

    fn env(&mut self, holder: &Value, scope: &mut Scope, out: &mut Collected) {
        for (key, value) in get(holder, "env").map(entries).unwrap_or_default() {
            let Some(raw) = text(value) else { continue };
            match expr::fill(&raw, scope, Place::Value) {
                Ok(value) => {
                    scope.env.insert(key.clone(), value.clone());
                    match out.env.iter_mut().find(|(name, _)| *name == key) {
                        Some(pair) => pair.1 = value,
                        None => out.env.push((key, value)),
                    }
                }
                Err(expr) => self.add(
                    NoteKind::Todo,
                    format!("The variable {key} is not carried over: its value needs ${{{{ {expr} }}}}, which only GitHub knows. Set it under `env`."),
                ),
            }
        }
    }

    /// Adds one job's steps. `false` when the job does not run on Oore.
    fn job(
        &mut self,
        id: &str,
        job: &Value,
        base: &Scope,
        out: &mut Collected,
        depth: usize,
    ) -> bool {
        let (combos, said) = matrix(job);
        if let Some(said) = said {
            self.add(
                NoteKind::Check,
                format!("The job {id} ran once per matrix value, each on its own machine. Here it is one build: {said}."),
            );
        }
        for (key, title) in [
            ("services", "service containers"),
            ("container", "a container"),
        ] {
            if get(job, key).is_some() {
                self.add(NoteKind::Dropped, format!("The job {id} used {title}. Oore's steps run on the runner itself, so start what the steps need in a step."));
            }
        }
        let mut ran = false;
        for combo in combos {
            let mut scope = base.clone();
            scope.matrix = combo;
            ran |= self.job_once(id, job, scope, out, depth);
        }
        if !ran {
            self.add(
                NoteKind::Dropped,
                format!(
                    "The job {id} ran on Windows and is left out. Oore builds on macOS and Linux."
                ),
            );
        }
        ran
    }

    fn job_once(
        &mut self,
        id: &str,
        job: &Value,
        mut scope: Scope,
        out: &mut Collected,
        depth: usize,
    ) -> bool {
        let runs_on = get(job, "runs-on")
            .map(|value| texts(value).join(" "))
            .and_then(|raw| expr::fill(&raw, &scope, Place::Value).ok())
            .unwrap_or_default();
        let (label, os, windows) = machine(&runs_on);
        if windows {
            return false;
        }
        scope.os = os;
        if label == Some("macos") || out.runs_on.is_none() {
            out.runs_on = label.or(out.runs_on);
        }
        if let Some(uses) = text_at(job, "uses") {
            // A reusable workflow: its jobs run here, with these inputs.
            let called = uses
                .strip_prefix("./")
                .and_then(|path| self.repo.get(path))
                .and_then(|raw| crate::yaml::parse(raw).ok());
            let Some(called) = called.filter(|_| depth < 3) else {
                self.add(NoteKind::Dropped, format!("The job {id} calls the workflow {uses}, which the import could not read. It is left out."));
                return true;
            };
            let mut inner = Scope {
                os: scope.os,
                ..Scope::default()
            };
            inner.inputs = inputs(&called);
            for (key, value) in get(job, "with").map(entries).unwrap_or_default() {
                if let Some(value) =
                    text(value).and_then(|raw| expr::fill(&raw, &scope, Place::Value).ok())
                {
                    inner.inputs.insert(key, value);
                }
            }
            self.env(&called, &mut inner, out);
            let jobs = get(&called, "jobs").map(entries).unwrap_or_default();
            for name in order(
                &jobs,
                &jobs
                    .iter()
                    .map(|(name, _)| name.clone())
                    .collect::<Vec<_>>(),
            ) {
                if let Some((_, job)) = jobs.iter().find(|(key, _)| *key == name) {
                    self.job(&name, job, &inner, out, depth + 1);
                }
            }
            return true;
        }
        self.env(job, &mut scope, out);
        let dir = path(job, &["defaults", "run", "working-directory"]).and_then(text);
        let before = out.steps.len();
        if let Some(steps) = get(job, "steps") {
            self.steps(steps, &scope, dir.as_deref(), out, depth);
        }
        // A step the build already has, from another matrix value or
        // another job, runs once.
        let mut at = before;
        while at < out.steps.len() {
            let again = out.steps[..at].iter().any(|step| {
                step.name == out.steps[at].name
                    && step.script == out.steps[at].script
                    && step.dir == out.steps[at].dir
            });
            if again && out.steps[at].left.is_none() {
                out.steps.remove(at);
            } else {
                at += 1;
            }
        }
        true
    }
}

fn inputs(workflow: &Value) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    let on = get(workflow, "on").or_else(|| get(workflow, "true"));
    for event in ["workflow_call", "workflow_dispatch"] {
        for (key, input) in on
            .and_then(|on| path(on, &[event, "inputs"]))
            .map(entries)
            .unwrap_or_default()
        {
            if let Some(default) = text_at(input, "default") {
                out.entry(key).or_insert(default);
            }
        }
    }
    out
}

fn needs(job: &Value) -> Vec<String> {
    texts_at(job, "needs")
}

/// The named jobs and everything they need, each after what it needs.
fn order(jobs: &[(String, &Value)], wanted: &[String]) -> Vec<String> {
    fn visit(name: &str, jobs: &[(String, &Value)], out: &mut Vec<String>, depth: usize) {
        if out.iter().any(|done| done == name) || depth > 32 {
            return;
        }
        let Some((_, job)) = jobs.iter().find(|(key, _)| key == name) else {
            return;
        };
        for need in needs(job) {
            visit(&need, jobs, out, depth + 1);
        }
        out.push(name.to_string());
    }
    let mut out = Vec::new();
    for name in wanted {
        visit(name, jobs, &mut out, 0);
    }
    out
}

const APP_WORDS: [&str; 12] = [
    "flutter ",
    "dart ",
    "gradlew",
    "xcodebuild",
    "fastlane",
    "npm ",
    "yarn ",
    "pnpm ",
    "pod ",
    "swift ",
    "melos ",
    "expo ",
];

fn installs_a_tool(line: &str) -> bool {
    let mut words = line.split_whitespace();
    matches!(words.next(), Some("npm" | "yarn" | "pnpm"))
        && matches!(words.next(), Some("i" | "install" | "add"))
        && words.any(|word| !word.starts_with('-'))
}

/// `on:` reads as the YAML 1.1 boolean `true` in some parsers.
fn on_of(workflow: &Value) -> Option<&Value> {
    get(workflow, "on").or_else(|| {
        workflow
            .as_mapping()?
            .iter()
            .find(|(key, _)| key.as_bool() == Some(true))
            .map(|(_, value)| value)
    })
}

/// The workflows of `.github/workflows`.
pub fn import(repo: &Repo, notes: &mut Notes) -> Result<(Vec<Flow>, Vec<String>), String> {
    let mut files: Vec<(&str, &str)> = repo
        .in_dir(DIR)
        .filter(|(path, _)| path.ends_with(".yml") || path.ends_with(".yaml"))
        .collect();
    files.sort();
    if files.is_empty() {
        return Err(format!("no workflows in {DIR}"));
    }
    let lanes = crate::fastlane::load(repo);
    let mut flows: Vec<Flow> = Vec::new();
    let mut taken = Vec::new();
    let mut read = Vec::new();
    let mut tools = BTreeSet::new();
    let mut secrets = BTreeSet::new();
    let mut skipped = Vec::new();
    let mut broken = Vec::new();
    for (file, raw) in files {
        let short = file.rsplit('/').next().unwrap_or(file);
        let stem = short.rsplit_once('.').map_or(short, |(stem, _)| stem);
        let Ok(root) = crate::yaml::parse(raw) else {
            broken.push(short.to_string());
            continue;
        };
        let on = on_of(&root);
        // A workflow only other workflows call is read where it is called.
        let only_called = on.is_some_and(|on| {
            let events: Vec<String> = match on {
                Value::Mapping(_) => entries(on).into_iter().map(|(key, _)| key).collect(),
                other => texts(other),
            };
            events == ["workflow_call"]
        });
        if only_called {
            continue;
        }
        let jobs = get(&root, "jobs").map(entries).unwrap_or_default();
        let base = Scope {
            inputs: inputs(&root),
            ..Scope::default()
        };
        let limits: BTreeMap<String, (Vec<Narrow>, Vec<String>)> = jobs
            .iter()
            .filter_map(|(id, job)| {
                Some((id.clone(), expr::narrowing(&text_at(job, "if")?, &base)))
            })
            .collect();
        let narrows = |id: &str| limits.get(id).is_some_and(|(narrow, _)| !narrow.is_empty());
        // A job is the end of a workflow when nothing waits for it, or only
        // jobs that run on fewer events do.
        let leaves: Vec<&String> = jobs
            .iter()
            .map(|(id, _)| id)
            .filter(|id| {
                let waiting: Vec<&String> = jobs
                    .iter()
                    .filter(|(_, job)| needs(job).contains(id))
                    .map(|(other, _)| other)
                    .collect();
                waiting.iter().all(|other| narrows(other))
            })
            .collect();
        let mut used = false;
        for leaf in &leaves {
            let wanted = if leaves.len() == 1 {
                stem.to_string()
            } else {
                format!("{stem}-{leaf}")
            };
            let key = assemble::workflow_key(&wanted, &taken);
            let mut flow = Flow {
                name: key.clone(),
                title: text_at(&root, "name"),
                ..Flow::default()
            };
            let mut flow_notes = Notes::default();
            let mut reader = Reader {
                repo,
                notes: &mut flow_notes,
                flow: key.clone(),
            };
            flow.on = triggers(on, &key, reader.notes);
            let mut out = Collected::default();
            let mut scope = base.clone();
            reader.env(&root, &mut scope, &mut out);
            let default_dir = path(&root, &["defaults", "run", "working-directory"]).and_then(text);
            let mut runs = true;
            for id in order(&jobs, std::slice::from_ref(*leaf)) {
                let Some((_, job)) = jobs.iter().find(|(name, _)| *name == id) else {
                    continue;
                };
                if let Some(condition) = text_at(job, "if") {
                    if expr::holds(&condition, &scope) == Some(false) {
                        runs &= id != **leaf;
                        continue;
                    }
                    let (limit, other) = limits.get(&id).cloned().unwrap_or_default();
                    narrow(&mut flow.on, &limit);
                    if !other.is_empty() {
                        reader.add(
                            NoteKind::Check,
                            format!(
                                "The job {id} ran only when {}. Here it always runs.",
                                other.join(" and ")
                            ),
                        );
                    }
                }
                let before = out.steps.len();
                let ran = reader.job(&id, job, &scope, &mut out, 0);
                runs &= ran || id != **leaf;
                if let Some(dir) = default_dir
                    .as_deref()
                    .filter(|_| path(job, &["defaults", "run", "working-directory"]).is_none())
                {
                    for step in &mut out.steps[before..] {
                        step.dir
                            .get_or_insert_with(|| dir.trim_start_matches("./").to_string());
                    }
                }
            }
            if !runs {
                notes.merge(flow_notes);
                continue;
            }
            flow.env = std::mem::take(&mut out.env);
            flow.flutter = out.flutter.take();
            flow.runs_on = out.runs_on;
            let mut effects = crate::fastlane::Effects::default();
            let steps =
                crate::fastlane::expand(std::mem::take(&mut out.steps), &lanes, &mut effects);
            let mut seen = assemble::add_steps(&mut flow, steps, &DIALECT, &mut flow_notes);
            assemble::add_artifacts(&mut flow, &out.artifacts, &mut flow_notes);
            assemble::default_artifacts(&mut flow);
            if let Some(play) = out.play.take() {
                stores::set_play(&mut flow, play, &mut flow_notes);
            }
            if let Some(store) = out.app_store.take() {
                stores::set_app_store(&mut flow, store, &mut flow_notes);
            }
            seen.signing.extend(out.signs.iter().copied());
            seen.signing
                .extend(effects.apply(&mut flow, &mut flow_notes));
            let all = {
                let mut all = String::new();
                for step in flow.steps() {
                    all.push_str(&step.run);
                    all.push('\n');
                }
                for (_, target) in &flow.targets {
                    all.push_str(&target.build);
                    all.push('\n');
                }
                all
            };
            // Installing one named package serves a script of the workflow,
            // such as a labeller. It says nothing about the app.
            let about_app = !flow.targets.is_empty()
                || all
                    .lines()
                    .filter(|line| !installs_a_tool(line))
                    .any(|line| {
                        APP_WORDS
                            .iter()
                            .any(|word| format!("{line} ").contains(word))
                    });
            if !about_app {
                // A linter of pull request titles, a docs deploy: not this app's build.
                continue;
            }
            stores::finish_signing(&mut flow, &seen.signing, &mut flow_notes);
            if !out.pins.is_empty() {
                let pins: Vec<&str> = out.pins.iter().map(String::as_str).collect();
                flow_notes.add(
                    NoteKind::Todo,
                    Some(&key),
                    format!("Install {} on the runner. GitHub installed those versions for each build; an Oore build uses what the runner has.", assemble::join_and(&pins)),
                );
            }
            if !out.unknown.is_empty() {
                let unknown: Vec<&str> = out.unknown.iter().map(String::as_str).collect();
                flow_notes.add(
                    NoteKind::Dropped,
                    Some(&key),
                    format!("Actions do not run on Oore. These are left out: {}. If the build needs what one did, add a step with a command that does it.", unknown.join(", ")),
                );
            }
            for (_, value) in &flow.env {
                collect_secrets(value, &mut secrets);
            }
            collect_secrets(&all, &mut secrets);
            tools.extend(seen.tools.iter().copied());
            if flow.target(Platform::Ios).is_some() || flow.target(Platform::Macos).is_some() {
                flow.runs_on = Some("macos");
            }
            notes.merge(flow_notes);
            taken.push(key);
            flows.push(flow);
            used = true;
        }
        if used {
            read.push(file.to_string());
        } else {
            skipped.push(short.to_string());
        }
    }
    if !skipped.is_empty() {
        notes.add(
            NoteKind::Dropped,
            None,
            format!(
                "Workflows that do not build or test the app are left out: {}. They can stay on GitHub Actions.",
                skipped.join(", ")
            ),
        );
    }
    if !broken.is_empty() {
        notes.add(
            NoteKind::Dropped,
            None,
            format!("Not valid YAML, so not read: {}.", broken.join(", ")),
        );
    }
    if flows.len() > 32 {
        let extra: Vec<String> = flows.drain(32..).map(|flow| flow.name).collect();
        notes.add(
            NoteKind::Dropped,
            None,
            format!(
                "A file holds 32 workflows at most. These are left out: {}.",
                extra.join(", ")
            ),
        );
    }
    stores::note_secrets(&secrets, &BTreeSet::new(), notes);
    assemble::note_tools(&tools, notes);
    read.extend(lanes.into_iter().map(|file| file.path));
    Ok((flows, read))
}

fn collect_secrets(text: &str, out: &mut BTreeSet<String>) {
    let mut rest = text;
    while let Some(at) = rest.find("${{ secrets.") {
        rest = &rest[at + 12..];
        let name: String = rest
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
            .collect();
        if !name.is_empty() {
            out.insert(name);
        }
    }
}

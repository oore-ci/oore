//! Reads `codemagic.yaml`.

use serde_yaml::Value;

use crate::assemble::{self, Dialect, ROOT, RawStep};
use crate::model::{AppStore, Flow, NoteKind, Notes, Platform, Play, Repo, Source};
use crate::stores;
use crate::yaml::{bool_at, entries, get, items, path, text, text_at, texts, texts_at};

pub const FILE: &str = "codemagic.yaml";

fn var(name: &str) -> Option<&'static str> {
    Some(match name {
        "CM_BUILD_DIR" | "FCI_BUILD_DIR" => ROOT,
        "CM_BRANCH" | "FCI_BRANCH" => "$BRANCH",
        "CM_COMMIT" | "FCI_COMMIT" => "$COMMIT_SHA",
        "CM_BUILD_ID" | "FCI_BUILD_ID" => "$BUILD_ID",
        "CM_PROJECT_ID" | "FCI_PROJECT_ID" => "$PROJECT_ID",
        _ => return None,
    })
}

fn foreign(name: &str) -> bool {
    name.starts_with("CM_") || name.starts_with("FCI_")
}

pub const DIALECT: Dialect = Dialect {
    source: Source::Codemagic,
    var,
    foreign,
    env_file: Some("CM_ENV"),
};

fn raw_steps(workflow: &Value) -> Vec<RawStep> {
    let dir = text_at(workflow, "working_directory");
    let mut out = Vec::new();
    for script in get(workflow, "scripts").map(items).unwrap_or_default() {
        if let Some(script) = text(script) {
            out.push(RawStep {
                script,
                dir: dir.clone(),
                ..RawStep::default()
            });
            continue;
        }
        let Some(body) = text_at(script, "script") else {
            continue;
        };
        let report = get(script, "test_report")
            .and_then(|report| text(report).or_else(|| text_at(report, "path")))
            .filter(|path| {
                !path.contains('*') && (path.ends_with(".xml") || path.ends_with(".json"))
            });
        // A pattern of report files has no twin: Oore reads one named file.
        out.push(RawStep {
            name: text_at(script, "name").unwrap_or_default(),
            script: body,
            ignore_failure: bool_at(script, "ignore_failure").unwrap_or(false),
            test_report: report,
            dir: text_at(script, "working_directory").or_else(|| dir.clone()),
            ..RawStep::default()
        });
    }
    out
}

/// A value that may be `$NAME`, read from the workflow's own variables.
fn resolved(flow: &Flow, value: &str) -> String {
    let name = value
        .trim()
        .trim_start_matches('$')
        .trim_start_matches('{')
        .trim_end_matches('}');
    match flow.env_value(name) {
        Some(known) if value.trim().starts_with('$') => known.to_string(),
        _ => value.trim().to_string(),
    }
}

fn triggers(workflow: &Value, flow: &mut Flow, notes: &mut Notes) {
    let name = flow.name.clone();
    let Some(triggering) = get(workflow, "triggering") else {
        notes.add(
            NoteKind::Check,
            Some(&name),
            "No triggers are set in the file. If Codemagic's settings started builds on pushes, set that on the pipeline's Settings tab.",
        );
        return;
    };
    let events = texts_at(triggering, "events");
    let mut include = Vec::new();
    let mut by_source = false;
    let mut excluded = false;
    for pattern in get(triggering, "branch_patterns")
        .map(items)
        .unwrap_or_default()
    {
        let Some(glob) = text_at(pattern, "pattern") else {
            continue;
        };
        if bool_at(pattern, "include") == Some(false) {
            excluded = true;
            continue;
        }
        by_source |= bool_at(pattern, "source") != Some(false);
        if glob != "*" {
            include.push(glob);
        }
    }
    if excluded {
        notes.add(
            NoteKind::Dropped,
            Some(&name),
            "Branches it left out (include: false) are not carried over. Oore's `on` lists the branches that build.",
        );
    }
    if events.iter().any(|event| event == "push") {
        flow.on.push = Some(include.clone());
    }
    if events
        .iter()
        .any(|event| event == "pull_request" || event == "pull_request_labeled")
    {
        if by_source && !include.is_empty() {
            flow.on.pull_request = Some(Vec::new());
            notes.add(
                NoteKind::Check,
                Some(&name),
                "Codemagic matched pull requests by the branch they come from. Oore matches the branch they go into, so every pull request builds. Narrow `on.pull_request.branches` if you want.",
            );
        } else {
            flow.on.pull_request = Some(include.clone());
        }
    }
    if events.iter().any(|event| event == "tag") {
        let tags: Vec<String> = get(triggering, "tag_patterns")
            .map(items)
            .unwrap_or_default()
            .into_iter()
            .filter(|pattern| bool_at(pattern, "include") != Some(false))
            .filter_map(|pattern| text_at(pattern, "pattern"))
            .collect();
        flow.on.tags = if tags.is_empty() {
            vec!["*".to_string()]
        } else {
            tags
        };
    }
    if let Some(includes) = path(workflow, &["when", "changeset", "includes"]) {
        flow.on.paths = texts(includes)
            .into_iter()
            .map(|glob| {
                let glob = glob
                    .trim_start_matches("./")
                    .trim_end_matches('/')
                    .to_string();
                if glob.contains('*') || glob.contains('.') {
                    glob
                } else {
                    format!("{glob}/**")
                }
            })
            .filter(|glob| glob != "." && !glob.is_empty())
            .collect();
    }
    if path(workflow, &["when", "changeset", "excludes"]).is_some() {
        notes.add(
            NoteKind::Dropped,
            Some(&name),
            "Paths that did not start a build (when.changeset.excludes) are not carried over. `on.paths` lists the paths that do.",
        );
    }
    if let Some(condition) = path(workflow, &["when", "condition"]).and_then(text) {
        notes.add(
            NoteKind::Dropped,
            Some(&name),
            format!("The condition \"{condition}\" is not carried over. Oore starts builds by branch, tag and path."),
        );
    }
}

fn environment(workflow: &Value, flow: &mut Flow, notes: &mut Notes) -> Vec<String> {
    let name = flow.name.clone();
    let Some(environment) = get(workflow, "environment") else {
        return Vec::new();
    };
    for (key, value) in get(environment, "vars").map(entries).unwrap_or_default() {
        if let Some(value) = text(value) {
            if value.starts_with("Encrypted(") {
                flow.set_env(&key, &format!("${{{{ secrets.{key} }}}}"));
                notes.command(
                    NoteKind::Todo,
                    None,
                    format!("Save the secret {key}. Its value was encrypted in the file; copy it from where you keep it."),
                    format!("oore secret set {key} --app <app>"),
                );
            } else {
                flow.set_env(&key, &value);
            }
        }
    }
    match text_at(environment, "flutter").as_deref() {
        None | Some("stable" | "default" | "fvm" | "beta" | "master" | "dev" | "main") => {}
        Some(version) => flow.flutter = Some(version.to_string()),
    }
    let mut pins = Vec::new();
    for (key, title) in [
        ("xcode", "Xcode"),
        ("cocoapods", "CocoaPods"),
        ("java", "Java"),
        ("node", "Node.js"),
        ("npm", "npm"),
        ("ruby", "Ruby"),
        ("ndk", "the Android NDK"),
        ("unity", "Unity"),
    ] {
        match text_at(environment, key).as_deref() {
            None | Some("latest" | "default" | "edge") => {}
            Some(version) => pins.push(format!("{title} {version}")),
        }
    }
    if !pins.is_empty() {
        notes.add(
            NoteKind::Todo,
            Some(&name),
            format!(
                "Install {} on the runner. Codemagic installed those versions for each build; an Oore build uses what the runner has.",
                pins.join(", ")
            ),
        );
    }
    if let Some(reference) = get(environment, "android_signing")
        .map(texts)
        .and_then(|names| names.into_iter().next())
    {
        flow.signing_android = Some(reference);
    }
    if let Some(signing) = get(environment, "ios_signing") {
        let kind = text_at(signing, "distribution_type").unwrap_or_else(|| "app_store".to_string());
        flow.signing_ios = Some(kind.replace('_', "-"));
    }
    texts_at(environment, "groups")
}

fn publishing(workflow: &Value, flow: &mut Flow, notes: &mut Notes) {
    let name = flow.name.clone();
    let Some(publishing) = get(workflow, "publishing") else {
        return;
    };
    if let Some(play) = get(publishing, "google_play") {
        let track = resolved(
            flow,
            &text_at(play, "track").unwrap_or_else(|| "internal".to_string()),
        );
        let rollout = get(play, "rollout_fraction").and_then(Value::as_f64);
        let spec = Play {
            track: stores::play_track(&track),
            rollout: rollout.filter(|fraction| *fraction > 0.0 && *fraction <= 1.0),
            draft: bool_at(play, "submit_as_draft"),
            in_app_update_priority: get(play, "in_app_update_priority")
                .and_then(Value::as_u64)
                .and_then(|priority| u8::try_from(priority).ok())
                .filter(|priority| *priority <= 5),
            listing_dir: None,
        };
        if bool_at(play, "changes_not_sent_for_review") == Some(true) {
            notes.add(
                NoteKind::Check,
                Some(&name),
                "changes_not_sent_for_review is not needed: Oore retries the upload that way when Google asks for it.",
            );
        }
        stores::set_play(flow, spec, notes);
    }
    if let Some(store) = get(publishing, "app_store_connect") {
        let to_store = bool_at(store, "submit_to_app_store") == Some(true);
        let spec = AppStore {
            app_store: to_store,
            groups: texts_at(store, "beta_groups"),
            submit_for_review: to_store.then_some(true),
            phased_release: bool_at(store, "phased_release"),
            release_type: text_at(store, "release_type").and_then(|kind| match kind.as_str() {
                "MANUAL" => Some("manual".to_string()),
                "AFTER_APPROVAL" => Some("after_approval".to_string()),
                "SCHEDULED" => Some("scheduled".to_string()),
                _ => None,
            }),
            earliest_release_date: text_at(store, "earliest_release_date"),
            cancel_previous_submission: bool_at(store, "cancel_previous_submissions"),
            listing_dir: None,
        };
        stores::set_app_store(flow, spec, notes);
    }
    if get(publishing, "firebase").is_some() {
        notes.add(
            NoteKind::Dropped,
            Some(&name),
            "The upload to Firebase App Distribution is not carried over. Oore gives testers install links itself (oore docs testers). To keep Firebase, add a step that runs firebase appdistribution:distribute.",
        );
    }
    for (key, title) in [("email", "email"), ("slack", "Slack")] {
        if get(publishing, key).is_some() {
            notes.add(
                NoteKind::Dropped,
                None,
                format!("Build messages by {title} are not in the file. Set them once for the app in Oore (oore docs notifications)."),
            );
        }
    }
    if let Some(scripts) = get(publishing, "scripts") {
        let steps = raw_steps(
            &serde_yaml::from_str::<Value>("{}")
                .map(|mut holder| {
                    if let Some(mapping) = holder.as_mapping_mut() {
                        mapping.insert("scripts".into(), scripts.clone());
                    }
                    holder
                })
                .unwrap_or_default(),
        );
        if !steps.is_empty() {
            let seen = assemble::add_steps(flow, steps, &DIALECT, notes);
            let _ = seen;
            notes.add(
                NoteKind::Check,
                Some(&name),
                "Its publishing scripts ran after Codemagic's uploads, also when the build failed. Here they are steps after the build, which run before Oore's uploads and only when the build worked.",
            );
        }
    }
    for (key, _) in entries(publishing) {
        if !matches!(
            key.as_str(),
            "google_play" | "app_store_connect" | "firebase" | "email" | "slack" | "scripts"
        ) {
            notes.add(
                NoteKind::Dropped,
                Some(&name),
                format!("Publishing to {key} is not carried over. Oore has no such upload; a step with your own command can do it."),
            );
        }
    }
}

fn machine(workflow: &Value, flow: &mut Flow, notes: &mut Notes) -> bool {
    let name = flow.name.clone();
    match text_at(workflow, "instance_type").as_deref() {
        Some(kind) if kind.starts_with("linux") => flow.runs_on = Some("linux"),
        Some(kind) if kind.starts_with("windows") => {
            notes.add(
                NoteKind::Dropped,
                Some(&name),
                "Windows builds are left out. Oore builds on macOS and Linux.",
            );
            return false;
        }
        Some(_) => flow.runs_on = Some("macos"),
        None => {}
    }
    if get(workflow, "max_build_duration").is_some() {
        notes.add(
            NoteKind::Dropped,
            None,
            "Time limits (max_build_duration) are not in the file. Set one on the pipeline's Settings tab.",
        );
    }
    if get(workflow, "cache").is_some() {
        notes.add(
            NoteKind::Builtin,
            None,
            "caches (Oore keeps Gradle, CocoaPods and pub caches on the runner)",
        );
    }
    if path(workflow, &["triggering", "cancel_previous_builds"]).is_some() {
        notes.add(
            NoteKind::Dropped,
            None,
            "cancel_previous_builds is not in the file. It is a setting of the pipeline in Oore.",
        );
    }
    if get(workflow, "inputs").is_some() {
        notes.add(
            NoteKind::Dropped,
            Some(&name),
            "Inputs asked when a build starts are not carried over. Oore has none; use a workflow per choice.",
        );
    }
    true
}

/// The workflows of `codemagic.yaml`.
pub fn import(repo: &Repo, notes: &mut Notes) -> Result<(Vec<Flow>, Vec<String>), String> {
    let raw = repo.get(FILE).ok_or_else(|| format!("no {FILE}"))?;
    let root =
        crate::yaml::parse(raw).map_err(|error| format!("{FILE} is not valid YAML: {error}"))?;
    let workflows = get(&root, "workflows").map(entries).unwrap_or_default();
    if workflows.is_empty() {
        return Err(format!("{FILE} has no workflows"));
    }
    let mut flows = Vec::new();
    let mut taken = Vec::new();
    let mut tools = std::collections::BTreeSet::new();
    let mut own_tools = std::collections::BTreeSet::new();
    let mut groups = std::collections::BTreeSet::new();
    let mut secrets = std::collections::BTreeSet::new();
    let lanes = crate::fastlane::load(repo);
    for (id, workflow) in workflows {
        let key = assemble::workflow_key(&id, &taken);
        taken.push(key.clone());
        let mut flow = Flow {
            name: key,
            title: text_at(workflow, "name"),
            ..Flow::default()
        };
        if !machine(workflow, &mut flow, notes) {
            continue;
        }
        groups.extend(environment(workflow, &mut flow, notes));
        triggers(workflow, &mut flow, notes);
        let mut effects = crate::fastlane::Effects::default();
        let steps = crate::fastlane::expand(raw_steps(workflow), &lanes, &mut effects);
        let mut seen = assemble::add_steps(&mut flow, steps, &DIALECT, notes);
        tools.extend(seen.tools.iter().copied());
        own_tools.extend(seen.codemagic_tools.iter().copied());
        assemble::add_artifacts(&mut flow, &texts_at(workflow, "artifacts"), notes);
        assemble::default_artifacts(&mut flow);
        publishing(workflow, &mut flow, notes);
        seen.signing.extend(effects.apply(&mut flow, notes));
        secrets.extend(effects.env.iter().cloned());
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
    stores::note_secrets(&secrets, &groups, notes);
    assemble::note_codemagic_tools(&own_tools, notes);
    assemble::note_tools(&tools, notes);
    let mut read = vec![FILE.to_string()];
    read.extend(lanes.into_iter().map(|file| file.path));
    Ok((flows, read))
}

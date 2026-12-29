//! Writes the workflows of an import as `.oore.yaml` text.

use crate::model::{AppStore, Flow, Item, Platform, Play, Source, Target, Triggers};

/// The schema line editors read to check and complete the file.
pub const SCHEMA_LINE: &str =
    "# yaml-language-server: $schema=https://docs.oore.build/schema/oore-yaml-v2.json\n";

fn looks_like_another_type(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "true" | "false" | "yes" | "no" | "on" | "off" | "null" | "~" | "y" | "n"
    ) || text.parse::<f64>().is_ok()
        || text.starts_with("0x")
        || text.starts_with("0o")
}

fn plain(text: &str, in_list: bool) -> bool {
    let Some(first) = text.chars().next() else {
        return false;
    };
    if !(first.is_ascii_alphanumeric() || matches!(first, '/' | '.' | '_')) {
        return false;
    }
    if text.ends_with([' ', ':']) || text.contains(": ") || text.contains(" #") {
        return false;
    }
    if looks_like_another_type(text) {
        return false;
    }
    text.chars().all(|c| {
        c.is_ascii_alphanumeric()
            || matches!(
                c,
                ' ' | '_' | '.' | '/' | '-' | '=' | '+' | '@' | '~' | '^' | '(' | ')'
            )
            || (!in_list
                && matches!(
                    c,
                    ':' | ','
                        | '*'
                        | '?'
                        | '$'
                        | '"'
                        | '\''
                        | '&'
                        | '|'
                        | '>'
                        | '<'
                        | ';'
                        | '!'
                        | '%'
                ))
    })
}

fn quoted(text: &str) -> String {
    format!("'{}'", text.replace('\'', "''"))
}

/// A one-line value.
fn scalar(text: &str) -> String {
    let secret = text.starts_with("${{ ") && text.ends_with(" }}") && !text[3..].contains("${{");
    if secret || plain(text, false) {
        text.to_string()
    } else {
        quoted(text)
    }
}

fn list(items: &[String]) -> String {
    let items: Vec<String> = items
        .iter()
        .map(|item| {
            if plain(item, true) {
                item.clone()
            } else {
                quoted(item)
            }
        })
        .collect();
    format!("[{}]", items.join(", "))
}

/// `key: value` for a command: on the line when it is simple, as a block
/// when it has several lines or characters YAML would read as its own.
fn command(out: &mut String, indent: usize, key: &str, text: &str) {
    let pad = " ".repeat(indent);
    let text = text.trim_end();
    let safe_line = !text.contains('\n') && plain(text, false) && text.len() <= 100;
    if safe_line {
        out.push_str(&format!("{pad}{key}: {text}\n"));
        return;
    }
    let header = if text.starts_with(' ') { "|2" } else { "|" };
    out.push_str(&format!("{pad}{key}: {header}\n"));
    for line in text.lines() {
        if line.is_empty() {
            out.push('\n');
        } else {
            out.push_str(&format!("{pad}  {line}\n"));
        }
    }
}

fn triggers(out: &mut String, indent: usize, on: &Triggers) {
    if on.is_empty() {
        return;
    }
    let pad = " ".repeat(indent);
    out.push_str(&format!("{pad}on:\n"));
    let branches = |out: &mut String, key: &str, branches: &Option<Vec<String>>| match branches {
        Some(branches) if branches.is_empty() => out.push_str(&format!("{pad}  {key}: true\n")),
        Some(branches) => out.push_str(&format!(
            "{pad}  {key}: {{ branches: {} }}\n",
            list(branches)
        )),
        None => {}
    };
    branches(out, "push", &on.push);
    branches(out, "pull_request", &on.pull_request);
    match on.tags.as_slice() {
        [] => {}
        [one] => out.push_str(&format!("{pad}  tag: {}\n", quoted(one))),
        tags => out.push_str(&format!("{pad}  tag: {}\n", list(tags))),
    }
    if !on.paths.is_empty() {
        out.push_str(&format!("{pad}  paths: {}\n", list(&on.paths)));
    }
}

fn play(out: &mut String, pad: &str, play: &Play) {
    out.push_str(&format!(
        "{pad}play:\n{pad}  track: {}\n",
        scalar(&play.track)
    ));
    if let Some(rollout) = play.rollout {
        out.push_str(&format!("{pad}  rollout: {rollout}\n"));
    }
    if let Some(draft) = play.draft {
        out.push_str(&format!("{pad}  draft: {draft}\n"));
    }
    if let Some(priority) = play.in_app_update_priority {
        out.push_str(&format!("{pad}  in_app_update_priority: {priority}\n"));
    }
    if let Some(dir) = &play.listing_dir {
        out.push_str(&format!("{pad}  listing_dir: {}\n", scalar(dir)));
    }
}

fn app_store(out: &mut String, pad: &str, store: &AppStore) {
    out.push_str(&format!("{pad}app_store:\n"));
    if !store.app_store {
        out.push_str(&format!("{pad}  destination: testflight\n"));
        if !store.groups.is_empty() {
            out.push_str(&format!("{pad}  groups: {}\n", list(&store.groups)));
        }
        return;
    }
    out.push_str(&format!("{pad}  destination: app_store\n"));
    if let Some(submit) = store.submit_for_review {
        out.push_str(&format!("{pad}  submit_for_review: {submit}\n"));
    }
    if let Some(phased) = store.phased_release {
        out.push_str(&format!("{pad}  phased_release: {phased}\n"));
    }
    if let Some(release_type) = &store.release_type {
        out.push_str(&format!("{pad}  release_type: {release_type}\n"));
    }
    if let Some(date) = &store.earliest_release_date {
        out.push_str(&format!("{pad}  earliest_release_date: {}\n", quoted(date)));
    }
    if let Some(cancel) = store.cancel_previous_submission {
        out.push_str(&format!("{pad}  cancel_previous_submission: {cancel}\n"));
    }
    if let Some(dir) = &store.listing_dir {
        out.push_str(&format!("{pad}  listing_dir: {}\n", scalar(dir)));
    }
}

fn targets(out: &mut String, indent: usize, targets: &[(Platform, Target)]) {
    if targets.is_empty() {
        return;
    }
    let pad = " ".repeat(indent);
    out.push_str(&format!("{pad}targets:\n"));
    for (platform, target) in targets {
        out.push_str(&format!("{pad}  {}:\n", platform.key()));
        command(out, indent + 4, "build", &target.build);
        if !target.artifacts.is_empty() {
            out.push_str(&format!("{pad}    artifacts:\n"));
            for pattern in &target.artifacts {
                out.push_str(&format!("{pad}      - {}\n", quoted(pattern)));
            }
        }
        if target.publish.play.is_some() || target.publish.app_store.is_some() {
            out.push_str(&format!("{pad}    publish:\n"));
            let inner = format!("{pad}      ");
            if let Some(spec) = &target.publish.play {
                play(out, &inner, spec);
            }
            if let Some(spec) = &target.publish.app_store {
                app_store(out, &inner, spec);
            }
        }
    }
}

fn steps(out: &mut String, indent: usize, items: &[Item]) {
    let only_build = items.iter().all(|item| matches!(item, Item::Build));
    if only_build {
        return;
    }
    let pad = " ".repeat(indent);
    out.push_str(&format!("{pad}steps:\n"));
    for item in items {
        match item {
            Item::Build => out.push_str(&format!("{pad}  - build\n")),
            Item::Run(step) => {
                out.push_str(&format!("{pad}  - name: {}\n", scalar(&step.name)));
                command(out, indent + 4, "run", &step.run);
                if let Some(device) = &step.device {
                    out.push_str(&format!("{pad}    device: {device}\n"));
                }
                if let Some(report) = &step.test_report {
                    out.push_str(&format!(
                        "{pad}    reports: {{ tests: {} }}\n",
                        scalar(report)
                    ));
                }
            }
            Item::Left { name, run, why } => {
                out.push_str(&format!("{pad}  # Not carried over: {name}. {why}\n"));
                for line in run.lines() {
                    out.push_str(&format!("{pad}  #   {line}\n"));
                }
            }
        }
    }
}

fn env(out: &mut String, indent: usize, env: &[(String, String)]) {
    if env.is_empty() {
        return;
    }
    let pad = " ".repeat(indent);
    out.push_str(&format!("{pad}env:\n"));
    for (name, value) in env {
        if value.contains('\n') {
            command(out, indent + 2, name, value);
        } else {
            out.push_str(&format!("{pad}  {name}: {}\n", scalar(value)));
        }
    }
}

fn signing(out: &mut String, indent: usize, flow: &Flow) {
    let mut parts = Vec::new();
    if let Some(name) = &flow.signing_android {
        parts.push(format!("android: {}", scalar(name)));
    }
    if let Some(name) = &flow.signing_ios {
        parts.push(format!("ios: {}", scalar(name)));
    }
    if !parts.is_empty() {
        out.push_str(&format!(
            "{}signing: {{ {} }}\n",
            " ".repeat(indent),
            parts.join(", ")
        ));
    }
}

/// The env entries every workflow has with the same value.
fn shared_env(flows: &[Flow]) -> Vec<(String, String)> {
    let Some((first, rest)) = flows.split_first() else {
        return Vec::new();
    };
    first
        .env
        .iter()
        .filter(|(name, value)| rest.iter().all(|flow| flow.env_value(name) == Some(value)))
        .cloned()
        .collect()
}

/// The file for these workflows. One workflow is written at the top level.
pub fn file(source: Source, read: &[String], flows: &[Flow]) -> String {
    let mut out = String::from(SCHEMA_LINE);
    out.push_str(&format!(
        "# Oore pipeline, written by oore import from {} ({}).\n\
         # Check it with: oore pipeline validate\n\
         # Reference: https://docs.oore.build/reference/config/oore-yaml-v2\n\
         version: 2\n",
        source.title(),
        read.join(", ")
    ));
    if let Some(flutter) = flows.iter().find_map(|flow| flow.flutter.as_deref()) {
        out.push_str(&format!("\napp:\n  flutter: {}\n", scalar(flutter)));
    }
    let linux = !flows.is_empty() && flows.iter().all(|flow| flow.runs_on == Some("linux"));
    if linux {
        out.push_str("\nruns_on: linux\n");
    }
    if let [flow] = flows {
        out.push('\n');
        triggers(&mut out, 0, &flow.on);
        for part in [
            signing as fn(&mut String, usize, &Flow),
            |out, indent, flow| env(out, indent, &flow.env),
        ] {
            let before = out.len();
            part(&mut out, 0, flow);
            if out.len() > before {
                out.push('\n');
            }
        }
        if !flow.on.is_empty() && !out.ends_with("\n\n") {
            out.push('\n');
        }
        targets(&mut out, 0, &flow.targets);
        if !flow.items.iter().all(|item| matches!(item, Item::Build)) {
            out.push('\n');
        }
        steps(&mut out, 0, &flow.items);
        return out;
    }
    let shared = shared_env(flows);
    if !shared.is_empty() {
        out.push('\n');
        env(&mut out, 0, &shared);
    }
    out.push_str("\nworkflows:\n");
    for (at, flow) in flows.iter().enumerate() {
        if at > 0 {
            out.push('\n');
        }
        if let Some(title) = flow.title.as_deref().filter(|title| *title != flow.name) {
            out.push_str(&format!("  # {}\n", title.replace('\n', " ")));
        }
        out.push_str(&format!("  {}:\n", flow.name));
        triggers(&mut out, 4, &flow.on);
        signing(&mut out, 4, flow);
        let own: Vec<(String, String)> = flow
            .env
            .iter()
            .filter(|pair| !shared.contains(pair))
            .cloned()
            .collect();
        env(&mut out, 4, &own);
        targets(&mut out, 4, &flow.targets);
        steps(&mut out, 4, &flow.items);
        if flow.items.iter().all(|item| matches!(item, Item::Build)) && flow.targets.is_empty() {
            out.push_str("    steps: []\n");
        }
    }
    out
}

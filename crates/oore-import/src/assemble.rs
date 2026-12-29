//! From the steps of another CI to a workflow of `.oore.yaml`: which steps
//! are the builds, which only did what Oore does itself, where the files
//! go, and which secrets the scripts read.

use std::collections::BTreeSet;

use crate::model::{Flow, Item, NoteKind, Notes, Platform, Source, Step};
use crate::shell;

/// A step as the other CI had it.
#[derive(Debug, Clone, Default)]
pub struct RawStep {
    pub name: String,
    pub script: String,
    pub ignore_failure: bool,
    pub test_report: Option<String>,
    /// The folder it ran in, when not the repository root.
    pub dir: Option<String>,
    /// The platforms it builds, when the script does not show it: a lane
    /// of fastlane, a step of another CI.
    pub builds: Vec<Platform>,
    /// The emulator or simulator it ran on, as the value of `device`.
    pub device: Option<String>,
    /// Why it cannot run on Oore. It is kept in the file as a comment.
    pub left: Option<String>,
}

/// How one CI names things in its scripts.
pub struct Dialect {
    pub source: Source,
    /// Oore's name for one of the CI's own variables, as shell text.
    pub var: fn(&str) -> Option<&'static str>,
    /// One of the CI's own variables that Oore has no twin for.
    pub foreign: fn(&str) -> bool,
    /// The variable naming the file where a step leaves `NAME=value` lines
    /// for the steps after it.
    pub env_file: Option<&'static str>,
}

/// Where imported steps leave values for later steps. Oore's steps do not
/// share variables, so the steps after a writer read this file first.
pub const ENV_FILE: &str = "${TMPDIR:-/tmp}/oore-env-$BUILD_ID";

fn read_env_file() -> String {
    format!("set -a; [ -f \"{ENV_FILE}\" ] && . \"{ENV_FILE}\"; set +a")
}

/// The repository root, wherever a script has moved to.
pub const ROOT: &str = "$(git rev-parse --show-toplevel)";

/// What the steps of one workflow asked of the machine and of signing.
#[derive(Debug, Default)]
pub struct Seen {
    /// Signing setup that was left out, per platform.
    pub signing: BTreeSet<Platform>,
    pub tools: BTreeSet<&'static str>,
    pub codemagic_tools: BTreeSet<&'static str>,
    /// Variables a step passes to later steps through the CI's env file.
    pub passed: BTreeSet<String>,
}

fn first_line(script: &str) -> String {
    let line = script
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty() && !line.starts_with('#') && !line.starts_with("set -"))
        .unwrap_or("Step");
    let mut name: String = line.chars().take(60).collect();
    if name.len() < line.len() {
        name.push('…');
    }
    name
}

/// A step name Oore accepts and the file does not have yet.
fn free_name(flow: &Flow, wanted: &str) -> String {
    let mut base: String = wanted.split_whitespace().collect::<Vec<_>>().join(" ");
    if base.is_empty() {
        base = "Step".to_string();
    }
    if base == "build"
        || base.starts_with("Build Android")
        || base.starts_with("Build iOS")
        || base.starts_with("Build macOS")
    {
        base = format!("Run {base}");
    }
    let base: String = base.chars().take(90).collect();
    let taken = |name: &str| flow.steps().any(|step| step.name == name);
    if !taken(&base) {
        return base;
    }
    (2..)
        .map(|n| format!("{base} ({n})"))
        .find(|name| !taken(name))
        .unwrap_or(base)
}

fn only_comments(script: &str) -> bool {
    script
        .lines()
        .all(|line| line.trim().is_empty() || line.trim_start().starts_with('#'))
}

const TOOLS: [(&str, &[&str]); 9] = [
    ("Node.js", &["npm", "npx", "yarn", "pnpm", "node", "bun"]),
    ("CocoaPods", &["pod"]),
    ("fastlane", &["fastlane"]),
    ("Ruby with Bundler", &["bundle", "gem"]),
    ("the .NET SDK", &["dotnet"]),
    ("the Firebase CLI", &["firebase"]),
    ("the Sentry CLI", &["sentry-cli"]),
    ("Maestro", &["maestro"]),
    ("Python", &["pip", "pip3", "python", "python3"]),
];

/// Codemagic's own command line tools, which its machines have installed.
const CODEMAGIC_TOOLS: [&str; 6] = [
    "google-play",
    "app-store-connect",
    "xcode-project",
    "keychain",
    "android-app-bundle",
    "universal-apk",
];

fn first_words(script: &str) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    for line in script.lines() {
        if line.trim_start().starts_with('#') {
            continue;
        }
        for part in line.split(['|', ';', '&', '(']) {
            let mut words = part.split_whitespace().skip_while(|word| {
                word.contains('=')
                    || matches!(*word, "sudo" | "exec" | "then" | "do" | "else" | "time")
            });
            if let Some(word) = words.next() {
                out.insert(word.trim_start_matches("$(").to_string());
            }
        }
    }
    out
}

fn look_at_tools(name: &str, script: &str, flow: &str, seen: &mut Seen, notes: &mut Notes) {
    let words = first_words(script);
    for (tool, commands) in TOOLS {
        if commands.iter().any(|command| words.contains(*command)) {
            seen.tools.insert(tool);
        }
    }
    if script.contains("get-latest-build-number")
        || script.contains("get-latest-testflight-build-number")
        || script.contains("get-latest-app-store-build-number")
    {
        notes.add(
            NoteKind::Todo,
            Some(flow),
            "A step asks the store for the last build number with a Codemagic tool. Oore gives every build a higher number in $OORE_VERSION_CODE: pass that as the build number instead.",
        );
    }
    seen.codemagic_tools.extend(
        CODEMAGIC_TOOLS
            .into_iter()
            .filter(|tool| words.contains(*tool)),
    );
    let _ = name;
    if script.contains("/Users/builder") || script.contains("$HOME/programs") {
        notes.add(
            NoteKind::Check,
            Some(flow),
            format!("\"{name}\" names a path of Codemagic's machines (/Users/builder or $HOME/programs). Change it to where the runner has it."),
        );
    }
    let installs = [
        "brew install",
        "apt-get install",
        "apt install",
        "gem install",
        "npm install -g",
        "pip install",
        "pip3 install",
    ];
    if let Some(install) = installs.iter().find(|install| script.contains(**install)) {
        notes.add(
            NoteKind::Check,
            Some(flow),
            format!("\"{name}\" installs tools on every build ({install}). The runner keeps what is installed, so install them there once and remove the line."),
        );
    }
    if script.contains("appdistribution:distribute") {
        notes.add(
            NoteKind::Check,
            Some(flow),
            format!("\"{name}\" still uploads to Firebase App Distribution. Oore gives testers install links itself (oore docs testers), so you may not need it."),
        );
    }
}

fn wrap_ignore_failure(script: &str) -> String {
    if script.contains('\n') {
        format!("{{\n{script}\n}} || true")
    } else {
        format!("{script} || true")
    }
}

/// Splits a script that builds two platforms where the second build's
/// command starts, so each target gets its own.
fn split_by_platform(script: &str) -> Option<Vec<(Platform, String)>> {
    let units = shell::units(script)?;
    let mut out: Vec<(Platform, Vec<String>)> = Vec::new();
    let mut pending: Vec<String> = Vec::new();
    for unit in units {
        match shell::build_platforms(&unit).as_slice() {
            [] => pending.push(unit),
            [platform] => match out.last_mut() {
                Some((last, lines)) if last == platform => {
                    lines.append(&mut pending);
                    lines.push(unit);
                }
                _ => {
                    let mut lines = std::mem::take(&mut pending);
                    lines.push(unit);
                    out.push((*platform, lines));
                }
            },
            _ => return None,
        }
    }
    let (_, last) = out.last_mut()?;
    last.append(&mut pending);
    Some(
        out.into_iter()
            .map(|(platform, lines)| (platform, lines.join("\n")))
            .collect(),
    )
}

/// Adds the steps to the workflow: builds become targets, signing setup is
/// left out, and everything else stays a step in its place.
pub fn add_steps(flow: &mut Flow, raw: Vec<RawStep>, dialect: &Dialect, notes: &mut Notes) -> Seen {
    let mut seen = Seen::default();
    let flow_name = flow.name.clone();
    // Oore signs the iOS builds of Flutter apps. Another iOS build keeps
    // the signing commands it came with.
    let flutter_ios = raw.iter().any(|step| {
        shell::build_platforms(&step.script).contains(&Platform::Ios)
            && step.script.contains("flutter")
    });
    let drops = |platform: Platform| platform == Platform::Android || flutter_ios;
    // Steps met after the first build. They join the next build's command,
    // so the order stays, or run after the builds when no build follows.
    let mut after_build: Vec<Step> = Vec::new();
    let mut built = false;

    for step in raw {
        let mut script = shell::dedent(&step.script);
        if only_comments(&script) {
            continue;
        }
        if let Some(why) = step.left {
            flow.items.push(Item::Left {
                name: if step.name.trim().is_empty() {
                    first_line(&script)
                } else {
                    step.name.trim().to_string()
                },
                run: script,
                why,
            });
            continue;
        }
        let name = if step.name.trim().is_empty() {
            first_line(&script)
        } else {
            step.name.trim().to_string()
        };
        let foreign: Vec<String> = shell::read_vars(&script)
            .into_iter()
            .filter(|var| {
                (dialect.var)(var).is_none()
                    && (dialect.foreign)(var)
                    && flow.env_value(var).is_none()
                    && dialect.env_file != Some(var.as_str())
            })
            .collect();
        let writes_env = dialect
            .env_file
            .is_some_and(|file| shell::read_vars(&script).contains(file));
        script = shell::map_vars(&script, &|var| {
            if dialect.env_file == Some(var) {
                return Some(ENV_FILE.to_string());
            }
            (dialect.var)(var).map(str::to_string)
        });
        let reads = shell::read_vars(&script);
        if seen.passed.contains("") || seen.passed.iter().any(|name| reads.contains(name)) {
            script = format!("{}\n{script}", read_env_file());
        }
        if writes_env {
            for line in script.lines().filter(|line| line.contains("oore-env-")) {
                for word in
                    line.split(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '='))
                {
                    if let Some((name, _)) = word.split_once('=')
                        && name.len() > 1
                        && name
                            .chars()
                            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')
                    {
                        // Every later step depends on the path, named or not.
                        seen.passed.insert(if name == "PATH" {
                            String::new()
                        } else {
                            name.to_string()
                        });
                    }
                }
            }
            if seen.passed.is_empty() {
                // Something is passed on, under a name the import could not read.
                seen.passed.insert(String::new());
            }
            notes.add(
                NoteKind::Check,
                Some(&flow_name),
                format!(
                    "\"{name}\" passes values to later steps through {}'s env file. Oore's steps do not share variables, so the value goes to a temporary file that the later steps read first.",
                    dialect.source.title()
                ),
            );
        }
        if !foreign.is_empty() {
            notes.add(
                NoteKind::Todo,
                Some(&flow_name),
                format!(
                    "\"{name}\" reads {}, which only {} sets. Oore has no such variable: change the command.",
                    foreign.iter().map(|var| format!("${var}")).collect::<Vec<_>>().join(", "),
                    dialect.source.title()
                ),
            );
        }
        if script.contains("--export-options-plist") && flutter_ios {
            script = shell::strip_flag(&script, "--export-options-plist");
        }
        match shell::units(&script) {
            Some(units) => {
                let mut kept = Vec::new();
                for unit in units {
                    match shell::signing_setup(&unit) {
                        Some(platform) if drops(platform) => {
                            seen.signing.insert(platform);
                        }
                        _ if unit.contains("flutter.sdk=") => {}
                        _ => kept.push(unit),
                    }
                }
                script = kept.join("\n");
                if only_comments(&script) {
                    continue;
                }
            }
            None => {
                if let Some(platform) = shell::mentions_signing(&script)
                    && drops(platform)
                {
                    seen.signing.insert(platform);
                    notes.add(
                        NoteKind::Check,
                        Some(&flow_name),
                        format!("\"{name}\" sets up {} signing in a longer script. Oore signs the build itself, so take that part out.", platform.title()),
                    );
                }
            }
        }
        if let Some(dir) = step
            .dir
            .as_deref()
            .filter(|dir| !dir.is_empty() && *dir != ".")
        {
            script = format!("cd {dir}\n{script}");
        }
        if step.ignore_failure {
            script = wrap_ignore_failure(&script);
        }
        look_at_tools(&name, &script, &flow_name, &mut seen, notes);

        let platforms = if step.builds.is_empty() {
            shell::build_platforms(&script)
        } else {
            step.builds.clone()
        };
        if platforms.is_empty() {
            let step = Step {
                name,
                run: script,
                test_report: step.test_report,
                device: step.device,
            };
            if built {
                after_build.push(step);
            } else {
                let name = free_name(flow, &step.name);
                flow.items.push(Item::Run(Step { name, ..step }));
            }
            continue;
        }
        let parts = if platforms.len() == 1 {
            vec![(platforms[0], script)]
        } else {
            split_by_platform(&script).filter(|_| step.builds.is_empty()).unwrap_or_else(|| {
                notes.add(
                    NoteKind::Check,
                    Some(&flow_name),
                    format!(
                        "\"{name}\" builds {} in one script that could not be split. It all runs as the {} build.",
                        platforms.iter().map(|p| p.title()).collect::<Vec<_>>().join(" and "),
                        platforms[0].title()
                    ),
                );
                vec![(platforms[0], script)]
            })
        };
        for (platform, script) in parts {
            if !built {
                flow.items.push(Item::Build);
                built = true;
            }
            let mut command = String::new();
            for step in after_build.drain(..) {
                command.push_str(&format!("# {}\n{}\n", step.name, step.run));
            }
            if !command.is_empty() {
                notes.add(
                    NoteKind::Check,
                    Some(&flow_name),
                    format!("Steps that ran between two builds are now part of the {} build's command, so they keep their place.", platform.title()),
                );
            }
            command.push_str(&script);
            let target = flow.target_mut(platform);
            if !target.build.is_empty() {
                target.build.push('\n');
            }
            target.build.push_str(&command);
        }
    }
    for step in after_build {
        let name = free_name(flow, &step.name);
        flow.items.push(Item::Run(Step { name, ..step }));
    }
    seen
}

fn usable_pattern(pattern: &str) -> Result<String, ()> {
    let mut pattern = pattern.trim().trim_start_matches("./").to_string();
    if pattern.starts_with('/') || pattern.starts_with('~') || pattern.contains('$') {
        return Err(());
    }
    if pattern
        .split('/')
        .any(|part| part.is_empty() || part == "." || part == "..")
    {
        return Err(());
    }
    if pattern.ends_with("/**") {
        pattern.push_str("/*");
    }
    if !pattern.contains('*') && !pattern.contains('?') {
        // Oore takes patterns only; this one still names the one file.
        pattern.push('*');
    }
    Ok(pattern)
}

fn pattern_platform(pattern: &str) -> Option<Platform> {
    let lower = pattern.to_ascii_lowercase();
    let ends = |exts: &[&str]| exts.iter().any(|ext| lower.contains(ext));
    if ends(&[".apk", ".aab", "mapping.txt", "/outputs/"]) {
        Some(Platform::Android)
    } else if ends(&[".ipa", ".xcarchive", ".dsym", "/ios/"]) {
        Some(Platform::Ios)
    } else if ends(&[".pkg", ".dmg", "/macos/"]) {
        Some(Platform::Macos)
    } else {
        None
    }
}

/// Gives the files the other CI kept to the targets that make them.
/// A signing tool of the old CI wrote `app-release-unsigned-signed.apk`
/// and the like. Oore signs the file the build made, under its own name.
fn without_signing_suffix(pattern: &str) -> String {
    let Some((stem, extension)) = pattern.rsplit_once('.') else {
        return pattern.to_string();
    };
    if !matches!(extension, "apk" | "aab") {
        return pattern.to_string();
    }
    let mut stem = stem.to_string();
    let mut cut = false;
    loop {
        let before = stem.len();
        for suffix in ["-signed", "-unsigned", "-aligned", "_signed", "_unsigned"] {
            if let Some(rest) = stem.strip_suffix(suffix) {
                stem = rest.to_string();
            }
        }
        if stem.len() == before {
            break;
        }
        cut = true;
    }
    if !cut {
        return pattern.to_string();
    }
    let star = if stem.ends_with('*') { "" } else { "*" };
    format!("{stem}{star}.{extension}")
}

pub fn add_artifacts(flow: &mut Flow, patterns: &[String], notes: &mut Notes) {
    let name = flow.name.clone();
    let mut lost = Vec::new();
    let mut outside = Vec::new();
    for raw in patterns {
        let Ok(pattern) = usable_pattern(raw) else {
            outside.push(raw.clone());
            continue;
        };
        let pattern = without_signing_suffix(&pattern);
        let wanted = pattern_platform(&pattern);
        let at = match wanted {
            Some(platform) => flow.targets.iter().position(|(key, _)| *key == platform),
            // A log or a report: the first build keeps it.
            None => (!flow.targets.is_empty()).then_some(0),
        };
        match at {
            Some(at) => {
                let artifacts = &mut flow.targets[at].1.artifacts;
                if !artifacts.contains(&pattern) {
                    artifacts.push(pattern);
                }
            }
            None => lost.push(raw.clone()),
        }
    }
    if !outside.is_empty() {
        notes.add(
            NoteKind::Dropped,
            Some(&name),
            format!(
                "Files outside the repository folder are not kept ({}). Oore keeps files from the repository folder; copy them there in a step to keep them.",
                outside.join(", ")
            ),
        );
    }
    if !lost.is_empty() {
        notes.add(
            NoteKind::Dropped,
            Some(&name),
            format!(
                "The files {} are not kept. Oore keeps the files of Android, iOS and macOS builds, and this workflow has no build that makes them.",
                lost.join(", ")
            ),
        );
    }
}

/// Names the files of a Gradle build that the other CI did not name. Oore
/// signs and uploads what the patterns match, so an Android build needs them.
pub fn default_artifacts(flow: &mut Flow) {
    for (platform, target) in &mut flow.targets {
        let has_package = target
            .artifacts
            .iter()
            .any(|pattern| pattern.ends_with(".aab") || pattern.ends_with(".apk"));
        if *platform != Platform::Android || has_package || target.build.contains("flutter build") {
            continue;
        }
        let Some((module, task)) = shell::gradle_task(&target.build) else {
            continue;
        };
        let mut dir = shell::build_dir(&target.build);
        let module = if module.is_empty() {
            "app".to_string()
        } else {
            module
        };
        if !dir.is_empty() {
            dir.push('/');
        }
        let pattern = if task.starts_with("bundle") {
            format!("{dir}{module}/build/outputs/bundle/**/*.aab")
        } else {
            format!("{dir}{module}/build/outputs/apk/**/*.apk")
        };
        target.artifacts.insert(0, pattern);
    }
}

/// Variables every machine has, which are not secrets to carry over.
const MACHINE_VARS: [&str; 44] = [
    "HOME",
    "PATH",
    "PWD",
    "USER",
    "SHELL",
    "TMPDIR",
    "LANG",
    "CI",
    "TERM",
    "OLDPWD",
    "HOSTNAME",
    "RANDOM",
    "SECONDS",
    "LINENO",
    "OSTYPE",
    "UID",
    "IFS",
    "BASH_SOURCE",
    "JAVA_HOME",
    "ANDROID_HOME",
    "ANDROID_SDK_ROOT",
    "ANDROID_NDK_HOME",
    "ANDROID_NDK_ROOT",
    "FLUTTER_ROOT",
    "FLUTTER_HOME",
    "GEM_HOME",
    "GRADLE_OPTS",
    "GRADLE_USER_HOME",
    "DEVELOPER_DIR",
    "PUB_CACHE",
    "NODE_OPTIONS",
    "XDG_CONFIG_HOME",
    "BUILD_NUMBER",
    "PROJECT_BUILD_NUMBER",
    "BUILD_ID",
    "BRANCH",
    "COMMIT_SHA",
    "PROJECT_ID",
    "PIPELINE_ID",
    "OORE_VERSION_CODE",
    "OORE_VERSION_NAME",
    "OORE_DEVICE_ID",
    "RUNNER_TEMP",
    "LC_ALL",
];

/// Every script of the workflow, builds included.
fn scripts(flow: &Flow) -> String {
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
}

/// The variables the scripts read that nothing in the file sets. The other
/// CI kept them as secrets, so the file reads them from Oore's secrets.
pub fn add_secrets(flow: &mut Flow, dialect: &Dialect, seen: &Seen) -> Vec<String> {
    let all = scripts(flow);
    let set = shell::set_vars(&all);
    let secrets: Vec<String> = shell::read_vars(&all)
        .into_iter()
        .filter(|var| {
            !set.contains(var)
                && !seen.passed.contains(var)
                && flow.env_value(var).is_none()
                && !MACHINE_VARS.contains(&var.as_str())
                && !(dialect.foreign)(var)
        })
        .collect();
    for secret in &secrets {
        flow.set_env(secret, &format!("${{{{ secrets.{secret} }}}}"));
    }
    secrets
}

/// Says once that steps still call Codemagic's own command line tools.
pub fn note_codemagic_tools(tools: &BTreeSet<&'static str>, notes: &mut Notes) {
    if tools.is_empty() {
        return;
    }
    let list: Vec<&str> = tools.iter().copied().collect();
    notes.add(
        NoteKind::Todo,
        None,
        format!(
            "Steps still run Codemagic's own tools ({}). Install them on the runner with pip3 install codemagic-cli-tools, or replace those commands.",
            list.join(", ")
        ),
    );
}

/// Says which tools the runner needs, once for the whole file.
pub fn note_tools(tools: &BTreeSet<&'static str>, notes: &mut Notes) {
    if tools.is_empty() {
        return;
    }
    let list: Vec<&str> = tools.iter().copied().collect();
    notes.add(
        NoteKind::Todo,
        None,
        format!(
            "The runner needs {}, which the steps call. Oore installs Flutter, not these.",
            join_and(&list)
        ),
    );
}

pub fn join_and(items: &[&str]) -> String {
    match items {
        [] => String::new(),
        [one] => (*one).to_string(),
        [rest @ .., last] => format!("{} and {last}", rest.join(", ")),
    }
}

/// A workflow key Oore accepts: letters, digits, `-` and `_`, at most 64.
pub fn workflow_key(name: &str, taken: &[String]) -> String {
    let mut key: String = name
        .trim()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '-'
            }
        })
        .collect();
    while key.contains("--") {
        key = key.replace("--", "-");
    }
    let key = key.trim_matches(['-', '_']);
    let key: String = key.chars().take(60).collect();
    let key = if key.is_empty() {
        "workflow".to_string()
    } else {
        key
    };
    if !taken.contains(&key) {
        return key;
    }
    (2..)
        .map(|n| format!("{key}-{n}"))
        .find(|candidate| !taken.contains(candidate))
        .unwrap_or(key)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signing_tool_names_are_dropped_from_patterns() {
        assert_eq!(
            without_signing_suffix(
                "app/build/outputs/apk/release/*-arm64-release-unsigned-signed.apk"
            ),
            "app/build/outputs/apk/release/*-arm64-release*.apk"
        );
        assert_eq!(without_signing_suffix("build/*.apk"), "build/*.apk");
        assert_eq!(
            without_signing_suffix("logs/*-signed.txt"),
            "logs/*-signed.txt"
        );
    }
}

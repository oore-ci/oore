//! Reads fastlane's `Fastfile`: which lanes build, sign, test and upload.
//!
//! A lane made only of actions the import knows, with plain arguments, is
//! written out as the commands and settings that do the same on Oore. Any
//! other lane is real Ruby, so it keeps running through fastlane, and the
//! import says what it still does by itself.

use std::collections::BTreeSet;

use crate::assemble::{self, Dialect, RawStep};
use crate::model::{AppStore, Flow, NoteKind, Notes, Platform, Play, Repo, Source};
use crate::ruby::{self, Block, Stmt, Val};
use crate::stores;

/// Where a repository keeps its Fastfiles: the folder fastlane runs in,
/// then the file.
pub const PLACES: [(&str, &str); 3] = [
    ("", "fastlane/Fastfile"),
    ("android", "android/fastlane/Fastfile"),
    ("ios", "ios/fastlane/Fastfile"),
];

fn none(_: &str) -> Option<&'static str> {
    None
}

fn never(_: &str) -> bool {
    false
}

pub const DIALECT: Dialect = Dialect {
    source: Source::Fastlane,
    var: none,
    foreign: never,
    env_file: None,
};

#[derive(Debug, Clone)]
struct Lane {
    platform: Option<String>,
    name: String,
    private: bool,
    /// The platform's `before_all`, then the lane's own statements.
    stmts: Vec<Stmt>,
    /// Calls inside `if`, loops and other blocks, for knowing what the lane
    /// does when it cannot be taken apart.
    nested: Vec<Stmt>,
    /// The lane has blocks, so its order of work is not a plain list.
    has_blocks: bool,
}

#[derive(Debug, Clone)]
pub struct Fastfile {
    pub path: String,
    /// The folder fastlane runs in. Empty at the repository root.
    base: String,
    lanes: Vec<Lane>,
    helpers: BTreeSet<String>,
    default_platform: Option<String>,
    /// `ENV` names the file reads and does not set.
    pub env: Vec<String>,
    bundler: bool,
    flutter: bool,
}

/// What a lane does, and how to do it without fastlane when that is known.
#[derive(Debug, Clone, Default)]
pub struct Plan {
    /// The commands that do the lane's work, in order. `None` when the
    /// lane has to keep running through fastlane.
    pub scripts: Option<Vec<String>>,
    /// What stood in the way of `scripts`.
    pub unknown: Vec<String>,
    pub builds: Vec<Platform>,
    pub play: Option<Play>,
    pub app_store: Option<AppStore>,
    pub signs: BTreeSet<Platform>,
    pub tests: bool,
    pub versions: bool,
    pub messages: bool,
    pub firebase: bool,
    pub artifacts: Vec<String>,
}

fn symbol_after<'a>(head: &'a str, word: &str) -> Option<&'a str> {
    let rest = head
        .strip_prefix(word)?
        .trim_start()
        .trim_start_matches('(')
        .trim_start();
    let rest = rest
        .strip_prefix(':')
        .or_else(|| rest.strip_prefix('"'))
        .or_else(|| rest.strip_prefix('\''))?;
    let len = rest
        .char_indices()
        .find(|(_, c)| !(c.is_ascii_alphanumeric() || *c == '_'))
        .map_or(rest.len(), |(at, _)| at);
    Some(&rest[..len])
}

fn all_statements(block: &Block, out: &mut Vec<Stmt>) {
    for inner in &block.blocks {
        out.extend(
            ruby::statements(&inner.lines)
                .iter()
                .map(|text| ruby::statement(text)),
        );
        all_statements(inner, out);
    }
}

fn join(base: &str, rest: &str) -> String {
    let mut parts: Vec<&str> = base.split('/').filter(|part| !part.is_empty()).collect();
    for part in rest.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            part => parts.push(part),
        }
    }
    parts.join("/")
}

fn in_dir(dir: &str, command: &str) -> String {
    if dir.is_empty() {
        command.to_string()
    } else {
        format!("cd {dir}\n{command}")
    }
}

fn capital(text: &str) -> String {
    let mut chars = text.chars();
    match chars.next() {
        Some(first) => first.to_ascii_uppercase().to_string() + chars.as_str(),
        None => String::new(),
    }
}

fn arg<'a>(named: &'a [(String, Val)], key: &str) -> Option<&'a Val> {
    named
        .iter()
        .find(|(name, _)| name == key)
        .map(|(_, value)| value)
}

const SIGNING: [&str; 22] = [
    "match",
    "sync_code_signing",
    "cert",
    "get_certificates",
    "sigh",
    "get_provisioning_profile",
    "create_keychain",
    "delete_keychain",
    "unlock_keychain",
    "setup_ci",
    "setup_circle_ci",
    "import_certificate",
    "update_code_signing_settings",
    "update_project_provisioning",
    "app_store_connect_api_key",
    "disable_automatic_code_signing",
    "enable_automatic_code_signing",
    "install_provisioning_profile",
    "update_project_team",
    "setup_travis",
    "match_nuke",
    "register_devices",
];

const VERSIONS: [&str; 14] = [
    "increment_build_number",
    "increment_version_number",
    "increment_version_code",
    "latest_testflight_build_number",
    "app_store_build_number",
    "google_play_track_version_codes",
    "get_version_number",
    "get_build_number",
    "android_set_version_code",
    "android_set_version_name",
    "increment_version_name",
    "android_get_version_code",
    "android_get_version_name",
    "number_of_commits",
];

const MESSAGES: [&str; 6] = [
    "slack",
    "discord_notifier",
    "teams",
    "mailgun",
    "notification",
    "say",
];

const NOTHING: [&str; 20] = [
    "ensure_git_status_clean",
    "ensure_git_branch",
    "clean_build_artifacts",
    "reset_git_repo",
    "opt_out_usage",
    "update_fastlane",
    "skip_docs",
    "default_platform",
    "desc",
    "xcversion",
    "xcodes",
    "xcode_select",
    "clear_derived_data",
    "echo",
    "println",
    "ensure_bundle_exec",
    "fastlane_version",
    "min_fastlane_version",
    "ensure_xcode_version",
    "git_pull",
];

impl Fastfile {
    fn read(repo: &Repo, base: &str, path: &str) -> Option<Fastfile> {
        let text = repo.get(path)?;
        let root = ruby::blocks(text);
        let mut file = Fastfile {
            path: path.to_string(),
            base: base.to_string(),
            lanes: Vec::new(),
            helpers: BTreeSet::new(),
            default_platform: None,
            env: Vec::new(),
            bundler: repo.has("Gemfile") || repo.has(&join(base, "Gemfile")),
            flutter: repo
                .get("pubspec.yaml")
                .is_some_and(|pubspec| pubspec.contains("flutter")),
        };
        let (read, set) = ruby::env_names(text);
        file.env = read
            .into_iter()
            .filter(|name| !set.contains(name) && !ci_owned(name))
            .collect();
        for line in &root.lines {
            if let Some(platform) = symbol_after(line.trim(), "default_platform") {
                file.default_platform = Some(platform.to_string());
            }
        }
        file.collect(&root, None);
        Some(file)
    }

    fn collect(&mut self, block: &Block, platform: Option<&str>) {
        let mut before = Vec::new();
        for inner in &block.blocks {
            if inner.head.starts_with("before_all") {
                before.extend(
                    ruby::statements(&inner.lines)
                        .iter()
                        .map(|text| ruby::statement(text)),
                );
                if !inner.blocks.is_empty() {
                    before.push(Stmt::Other("a block in before_all".to_string()));
                }
            }
        }
        for inner in &block.blocks {
            let head = inner.head.as_str();
            if let Some(name) = symbol_after(head, "platform") {
                self.collect(inner, Some(name));
            } else if let Some(name) =
                symbol_after(head, "lane").or_else(|| symbol_after(head, "private_lane"))
            {
                let mut stmts = before.clone();
                stmts.extend(
                    ruby::statements(&inner.lines)
                        .iter()
                        .map(|text| ruby::statement(text)),
                );
                let mut nested = Vec::new();
                all_statements(inner, &mut nested);
                self.lanes.push(Lane {
                    platform: platform.map(str::to_string),
                    name: name.to_string(),
                    private: head.starts_with("private_lane"),
                    stmts,
                    nested,
                    has_blocks: !inner.blocks.is_empty(),
                });
            } else if let Some(rest) = head.strip_prefix("def ") {
                let name: String = rest
                    .trim_start_matches("self.")
                    .chars()
                    .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                    .collect();
                self.helpers.insert(name);
            }
        }
    }

    fn lane(&self, platform: Option<&str>, name: &str) -> Option<&Lane> {
        self.lanes
            .iter()
            .find(|lane| lane.name == name && lane.platform.as_deref() == platform)
            .or_else(|| {
                self.lanes
                    .iter()
                    .find(|lane| lane.name == name && lane.platform.is_none())
            })
    }

    /// The lane a `fastlane` command line names: `[platform] lane`.
    fn named(&self, words: &[&str]) -> Option<&Lane> {
        match words {
            [platform, name, ..]
                if self
                    .lanes
                    .iter()
                    .any(|lane| lane.platform.as_deref() == Some(platform)) =>
            {
                self.lane(Some(platform), name)
            }
            [name, ..] => self
                .lane(self.default_platform.as_deref(), name)
                .or_else(|| self.lanes.iter().find(|lane| lane.name == *name)),
            [] => None,
        }
    }

    fn lane_platform(lane: &Lane) -> Option<Platform> {
        match lane.platform.as_deref() {
            Some("android") => Some(Platform::Android),
            Some("ios") => Some(Platform::Ios),
            Some("mac") => Some(Platform::Macos),
            _ => None,
        }
    }

    fn gradle(
        &self,
        named: &[(String, Val)],
        plan: &mut Plan,
        scripts: &mut Vec<String>,
    ) -> Result<(), String> {
        let text = |key: &str| -> Result<Option<String>, String> {
            match arg(named, key) {
                None => Ok(None),
                Some(value) => value
                    .text()
                    .map(Some)
                    .ok_or_else(|| format!("gradle's {key} is worked out in Ruby")),
            }
        };
        let mut tasks: Vec<String> = match arg(named, "tasks") {
            Some(Val::List(items)) => items.iter().filter_map(Val::text).collect(),
            _ => text("task")?
                .map(|task| task.split_whitespace().map(str::to_string).collect())
                .unwrap_or_default(),
        };
        let build_type = text("build_type")?.unwrap_or_default();
        let flavor = text("flavor")?.unwrap_or_default();
        let dir = join(&self.base, &text("project_dir")?.unwrap_or_default());
        let builds: Vec<&String> = tasks
            .iter()
            .filter(|task| {
                let task = task.rsplit(':').next().unwrap_or(task);
                task.starts_with("assemble") || task.starts_with("bundle")
            })
            .collect();
        let Some(kind) = builds
            .first()
            .map(|task| task.rsplit(':').next().unwrap_or(task).to_string())
        else {
            // `gradle(task: "test")` and the like.
            tasks.retain(|task| task != "clean");
            if !tasks.is_empty() {
                plan.tests |= tasks
                    .iter()
                    .any(|task| task.to_ascii_lowercase().contains("test"));
                scripts.push(in_dir(&dir, &format!("./gradlew {}", tasks.join(" "))));
            }
            return Ok(());
        };
        let bundle = kind.starts_with("bundle");
        if !plan.builds.contains(&Platform::Android) {
            plan.builds.push(Platform::Android);
        }
        let mut properties = Vec::new();
        if let Some(Val::Map(pairs)) = arg(named, "properties") {
            for (key, value) in pairs {
                let value = value
                    .text()
                    .ok_or_else(|| format!("the Gradle property {key} is worked out in Ruby"))?;
                properties.push((key.clone(), value));
            }
        } else if arg(named, "properties").is_some() {
            return Err("gradle's properties are worked out in Ruby".to_string());
        }
        let flags = text("flags")?.unwrap_or_default();
        if self.flutter {
            // A Flutter app's Gradle build is `flutter build`, which also
            // prepares what Gradle needs from Flutter.
            let mut command = format!("flutter build {}", if bundle { "appbundle" } else { "apk" });
            let lower = format!("{kind}{build_type}").to_ascii_lowercase();
            command.push_str(if lower.contains("debug") {
                " --debug"
            } else if lower.contains("profile") {
                " --profile"
            } else {
                " --release"
            });
            if !flavor.is_empty() {
                command.push_str(&format!(" --flavor {flavor}"));
            }
            for (key, value) in &properties {
                match key.as_str() {
                    "android.injected.version.code" => {
                        command.push_str(&format!(" --build-number={value}"))
                    }
                    "android.injected.version.name" => {
                        command.push_str(&format!(" --build-name={value}"))
                    }
                    _ => {
                        return Err(format!(
                            "the Gradle property {key} has no flutter build flag"
                        ));
                    }
                }
            }
            scripts.push(command);
            return Ok(());
        }
        let mut command = String::from("./gradlew");
        for task in &tasks {
            let last = task.rsplit(':').next().unwrap_or(task);
            if last.starts_with("assemble") || last.starts_with("bundle") {
                command.push_str(&format!(
                    " {task}{}{}",
                    capital(&flavor),
                    capital(&build_type)
                ));
            } else {
                command.push_str(&format!(" {task}"));
            }
        }
        for (key, value) in &properties {
            command.push_str(&format!(" -P{key}={value}"));
        }
        if !flags.is_empty() {
            command.push_str(&format!(" {flags}"));
        }
        let prefix = if dir.is_empty() {
            String::new()
        } else {
            format!("{dir}/")
        };
        plan.artifacts.push(if bundle {
            format!("{prefix}**/build/outputs/bundle/**/*.aab")
        } else {
            format!("{prefix}**/build/outputs/apk/**/*.apk")
        });
        scripts.push(in_dir(&dir, &command));
        Ok(())
    }

    fn play(named: &[(String, Val)]) -> Play {
        let text = |key: &str| arg(named, key).and_then(Val::text);
        Play {
            track: stores::play_track(&text("track").unwrap_or_else(|| "production".to_string())),
            rollout: text("rollout")
                .and_then(|rollout| rollout.parse::<f64>().ok())
                .filter(|rollout| *rollout > 0.0 && *rollout <= 1.0),
            draft: (text("release_status").as_deref() == Some("draft")).then_some(true),
            in_app_update_priority: text("in_app_update_priority")
                .and_then(|priority| priority.parse().ok())
                .filter(|priority| *priority <= 5),
            listing_dir: None,
        }
    }

    fn groups(named: &[(String, Val)]) -> Vec<String> {
        match arg(named, "groups") {
            Some(Val::List(items)) => items.iter().filter_map(Val::text).collect(),
            Some(Val::Str(text)) => text
                .split(',')
                .map(|group| group.trim().to_string())
                .filter(|group| !group.is_empty())
                .collect(),
            _ => Vec::new(),
        }
    }

    /// Works through a lane's statements. `depth` stops lanes that call
    /// each other in a circle.
    fn walk(&self, lane: &Lane, plan: &mut Plan, scripts: &mut Vec<String>, depth: usize) {
        if lane.has_blocks {
            plan.unknown.push("Ruby blocks (if, loops)".to_string());
            self.glance(&lane.nested, plan);
        }
        for stmt in &lane.stmts {
            let Stmt::Call {
                name,
                plain,
                named,
                dir,
            } = stmt
            else {
                let Stmt::Other(text) = stmt else { continue };
                if !(text.starts_with("UI.")
                    || text.starts_with("puts ")
                    || text.starts_with("require "))
                {
                    let short: String = text.chars().take(40).collect();
                    plan.unknown.push(format!("Ruby code ({short})"));
                }
                continue;
            };
            let name = name.as_str();
            if matches!(name, "gradle" | "build_android_app") {
                if let Err(why) = self.gradle(named, plan, scripts) {
                    plan.unknown.push(why);
                    if !plan.builds.contains(&Platform::Android) {
                        plan.builds.push(Platform::Android);
                    }
                }
            } else if name == "sh" {
                let words: Option<Vec<String>> = plain.iter().map(Val::text).collect();
                let command = match (words, arg(named, "command").and_then(Val::text)) {
                    (Some(words), _) if !words.is_empty() => words.join(" "),
                    (_, Some(command)) => command,
                    _ => {
                        plan.unknown
                            .push("a shell command worked out in Ruby".to_string());
                        continue;
                    }
                };
                if command.contains("--config-only") {
                    continue;
                }
                // fastlane runs `sh` in its own folder.
                let at = join(&join(&self.base, "fastlane"), dir.as_deref().unwrap_or(""));
                for platform in crate::shell::build_platforms(&command) {
                    if !plan.builds.contains(&platform) {
                        plan.builds.push(platform);
                    }
                }
                scripts.push(in_dir(&at, &command));
            } else if matches!(
                name,
                "build_app" | "gym" | "build_ios_app" | "build_mac_app"
            ) {
                let platform = if name == "build_mac_app" {
                    Platform::Macos
                } else {
                    Platform::Ios
                };
                if !plan.builds.contains(&platform) {
                    plan.builds.push(platform);
                }
                if !self.flutter || platform != Platform::Ios {
                    plan.unknown
                        .push(format!("{name}, which builds and signs a native app"));
                    continue;
                }
                let mut command = String::from("flutter build ipa --release");
                match arg(named, "scheme").map(|scheme| scheme.text()) {
                    None => {}
                    Some(Some(scheme)) if scheme == "Runner" => {}
                    Some(Some(scheme)) => command.push_str(&format!(" --flavor {scheme}")),
                    Some(None) => {
                        plan.unknown.push("a scheme worked out in Ruby".to_string());
                        continue;
                    }
                }
                scripts.push(command);
            } else if matches!(name, "upload_to_play_store" | "supply") {
                plan.play = Some(Self::play(named));
            } else if matches!(name, "upload_to_testflight" | "pilot" | "testflight") {
                plan.app_store = Some(AppStore {
                    groups: Self::groups(named),
                    ..AppStore::default()
                });
            } else if matches!(name, "upload_to_app_store" | "deliver" | "appstore") {
                let flag = |key: &str| arg(named, key).and_then(Val::truthy);
                plan.app_store = Some(AppStore {
                    app_store: true,
                    submit_for_review: flag("submit_for_review"),
                    phased_release: flag("phased_release"),
                    release_type: flag("automatic_release")
                        .map(|auto| if auto { "after_approval" } else { "manual" }.to_string()),
                    ..AppStore::default()
                });
            } else if SIGNING.contains(&name) {
                plan.signs
                    .insert(Self::lane_platform(lane).unwrap_or(Platform::Ios));
            } else if VERSIONS.contains(&name) {
                plan.versions = true;
            } else if MESSAGES.contains(&name) {
                plan.messages = true;
            } else if name == "firebase_app_distribution" {
                plan.firebase = true;
            } else if name == "cocoapods" {
                let dir = arg(named, "podfile").and_then(Val::text).map(|podfile| {
                    let folder = podfile
                        .trim_end_matches("Podfile")
                        .trim_end_matches('/')
                        .to_string();
                    join(&self.base, &folder)
                });
                scripts.push(in_dir(
                    &dir.unwrap_or_else(|| self.base.clone()),
                    "pod install",
                ));
            } else if matches!(name, "run_tests" | "scan") {
                plan.tests = true;
                plan.unknown.push(format!("{name}, which runs Xcode tests"));
            } else if NOTHING.contains(&name) {
            } else if let Some(other) = self
                .lane(lane.platform.as_deref(), name)
                .filter(|_| depth < 4)
            {
                if plain.is_empty() && named.is_empty() {
                    self.walk(other, plan, scripts, depth + 1);
                } else {
                    plan.unknown
                        .push(format!("the lane {name} called with options"));
                    self.glance(&other.stmts, plan);
                    self.glance(&other.nested, plan);
                }
            } else if self.helpers.contains(name) {
                plan.unknown.push(format!("the Ruby method {name}"));
            } else {
                plan.unknown.push(format!("the action {name}"));
            }
        }
    }

    /// Notes what statements do, without taking them apart: enough to say
    /// what a lane builds and where it uploads.
    fn glance(&self, stmts: &[Stmt], plan: &mut Plan) {
        for stmt in stmts {
            let Stmt::Call {
                name, plain, named, ..
            } = stmt
            else {
                continue;
            };
            let mut add = |platform: Platform| {
                if !plan.builds.contains(&platform) {
                    plan.builds.push(platform);
                }
            };
            match name.as_str() {
                "gradle" | "build_android_app" => {
                    let tasks = format!(
                        "{} {:?}",
                        arg(named, "task").and_then(Val::text).unwrap_or_default(),
                        arg(named, "tasks")
                    );
                    if tasks.contains("assemble") || tasks.contains("bundle") {
                        add(Platform::Android);
                    }
                }
                "build_app" | "gym" | "build_ios_app" => add(Platform::Ios),
                "build_mac_app" => add(Platform::Macos),
                "sh" => {
                    let command: Vec<String> = plain.iter().filter_map(Val::text).collect();
                    for platform in crate::shell::build_platforms(&command.join(" ")) {
                        add(platform);
                    }
                }
                "upload_to_play_store" | "supply" => plan.play = Some(Self::play(named)),
                "upload_to_testflight" | "pilot" | "testflight" => {
                    plan.app_store = Some(AppStore {
                        groups: Self::groups(named),
                        ..AppStore::default()
                    });
                }
                "upload_to_app_store" | "deliver" | "appstore" => {
                    plan.app_store = Some(AppStore {
                        app_store: true,
                        ..AppStore::default()
                    });
                }
                "run_tests" | "scan" => plan.tests = true,
                name if SIGNING.contains(&name) => {
                    plan.signs.insert(Platform::Ios);
                }
                name => {
                    if let Some(other) = self.lanes.iter().find(|lane| lane.name == name)
                        && !std::ptr::eq(other.stmts.as_ptr(), stmts.as_ptr())
                        && plan.unknown.len() < 32
                    {
                        plan.unknown.push(String::new());
                        self.glance(&other.stmts, plan);
                        self.glance(&other.nested, plan);
                    }
                }
            }
        }
    }

    fn plan(&self, lane: &Lane) -> Plan {
        let mut plan = Plan::default();
        let mut scripts = Vec::new();
        self.walk(lane, &mut plan, &mut scripts, 0);
        plan.unknown.retain(|why| !why.is_empty());
        plan.unknown.dedup();
        if plan.unknown.is_empty() {
            plan.scripts = Some(scripts);
        } else {
            // What the lane does is still worth knowing.
            self.glance(&lane.stmts, &mut plan);
            plan.unknown.retain(|why| !why.is_empty());
        }
        plan
    }

    fn command(&self, lane: &Lane) -> String {
        let fastlane = if self.bundler {
            "bundle exec fastlane"
        } else {
            "fastlane"
        };
        let call = match &lane.platform {
            Some(platform) => format!("{fastlane} {platform} {}", lane.name),
            None => format!("{fastlane} {}", lane.name),
        };
        in_dir(&self.base, &call)
    }
}

/// Every Fastfile of the repository.
/// A variable the old CI set by itself. It is no secret of the app.
fn ci_owned(name: &str) -> bool {
    const PREFIXES: [&str; 9] = [
        "BITRISE_",
        "BITRISEIO_",
        "CM_",
        "FCI_",
        "GITHUB_",
        "RUNNER_",
        "CIRCLE_",
        "TRAVIS_",
        "FASTLANE_",
    ];
    name == "CI"
        || name == "HOME"
        || name == "PWD"
        || PREFIXES.iter().any(|prefix| name.starts_with(prefix))
}

pub fn load(repo: &Repo) -> Vec<Fastfile> {
    PLACES
        .iter()
        .filter_map(|(base, path)| Fastfile::read(repo, base, path))
        .collect()
}

/// What a lane's own uploads, signing and messages mean for the workflow.
/// `kept` says the lane still runs through fastlane.
fn settle(
    flow: &mut Flow,
    plan: &Plan,
    kept: bool,
    lane: &str,
    notes: &mut Notes,
) -> BTreeSet<Platform> {
    let name = flow.name.clone();
    let mut signs = BTreeSet::new();
    if kept {
        let mut does = Vec::new();
        if !plan.signs.is_empty() {
            does.push("signs the app");
        }
        if plan.play.is_some() {
            does.push("uploads to Google Play");
        }
        if plan.app_store.is_some() {
            does.push("uploads to App Store Connect");
        }
        let why: Vec<&str> = plan.unknown.iter().map(String::as_str).take(3).collect();
        notes.add(
            NoteKind::Check,
            Some(&name),
            format!(
                "The lane {lane} still runs through fastlane, because it uses {}.{}",
                assemble::join_and(&why),
                if does.is_empty() {
                    String::new()
                } else {
                    format!(
                        " It {} by itself, with the keys fastlane had, so Oore does not.",
                        assemble::join_and(&does)
                    )
                }
            ),
        );
        return signs;
    }
    signs.clone_from(&plan.signs);
    if let Some(play) = plan.play.clone() {
        stores::set_play(flow, play, notes);
    }
    if let Some(store) = plan.app_store.clone() {
        stores::set_app_store(flow, store, notes);
    }
    if plan.versions {
        notes.add(
            NoteKind::Check,
            Some(&name),
            "fastlane set the build number. Oore gives every build a higher number in $OORE_VERSION_CODE: pass it to the build, such as --build-number=$OORE_VERSION_CODE.",
        );
    }
    if plan.messages {
        notes.add(
            NoteKind::Dropped,
            None,
            "Build messages sent from fastlane (Slack and the like) are not in the file. Set them once for the app in Oore (oore docs notifications).",
        );
    }
    if plan.firebase {
        notes.add(
            NoteKind::Dropped,
            Some(&name),
            "The upload to Firebase App Distribution is not carried over. Oore gives testers install links itself (oore docs testers).",
        );
    }
    signs
}

fn script_name(script: &str) -> String {
    let line = script
        .lines()
        .rfind(|line| !line.starts_with("cd "))
        .unwrap_or(script);
    let words: Vec<&str> = line.split_whitespace().take(3).collect();
    match words.as_slice() {
        ["pod", "install", ..] => "Install pods".to_string(),
        ["./gradlew", task, ..] => format!("Gradle {task}"),
        _ => words.join(" "),
    }
}

/// The steps a lane becomes, and what else it settles.
fn lane_steps(
    file: &Fastfile,
    lane: &Lane,
    plan: &Plan,
    env: &mut BTreeSet<String>,
) -> Vec<RawStep> {
    match &plan.scripts {
        Some(scripts) => scripts
            .iter()
            .map(|script| RawStep {
                name: script_name(script),
                script: script.clone(),
                ..RawStep::default()
            })
            .collect(),
        None => {
            env.extend(file.env.iter().cloned());
            let mut steps = Vec::new();
            if file.bundler {
                steps.push(RawStep {
                    name: "Install gems".to_string(),
                    script: in_dir(&file.base, "bundle install"),
                    ..RawStep::default()
                });
            }
            let title = match &lane.platform {
                Some(platform) => format!("fastlane {platform} {}", lane.name),
                None => format!("fastlane {}", lane.name),
            };
            steps.push(RawStep {
                name: title,
                script: file.command(lane),
                builds: plan.builds.clone(),
                ..RawStep::default()
            });
            steps
        }
    }
}

/// The workflows of a repository whose only setup is fastlane: one per lane
/// that builds or tests.
pub fn import(repo: &Repo, notes: &mut Notes) -> Result<(Vec<Flow>, Vec<String>), String> {
    let files = load(repo);
    if files.is_empty() {
        return Err("no fastlane/Fastfile".to_string());
    }
    let mut flows = Vec::new();
    let mut taken = Vec::new();
    let mut tools = BTreeSet::new();
    let mut secrets = BTreeSet::new();
    let mut skipped = Vec::new();
    for file in &files {
        for lane in file.lanes.iter().filter(|lane| !lane.private) {
            let plan = file.plan(lane);
            if plan.builds.is_empty() && !plan.tests {
                skipped.push(lane.name.clone());
                continue;
            }
            let wanted = match (&lane.platform, file.base.as_str()) {
                (Some(platform), _) => format!("{platform}-{}", lane.name),
                (None, "") => lane.name.clone(),
                (None, base) => format!("{base}-{}", lane.name),
            };
            let key = assemble::workflow_key(&wanted, &taken);
            taken.push(key.clone());
            let mut flow = Flow {
                name: key,
                ..Flow::default()
            };
            let mut env = BTreeSet::new();
            let steps = lane_steps(file, lane, &plan, &mut env);
            let seen = assemble::add_steps(&mut flow, steps, &DIALECT, notes);
            tools.extend(seen.tools.iter().copied());
            assemble::add_artifacts(&mut flow, &plan.artifacts, notes);
            assemble::default_artifacts(&mut flow);
            let mut signs = settle(&mut flow, &plan, plan.scripts.is_none(), &lane.name, notes);
            signs.extend(seen.signing.iter().copied());
            stores::finish_signing(&mut flow, &signs, notes);
            for name in env {
                flow.set_env(&name, &format!("${{{{ secrets.{name} }}}}"));
                secrets.insert(name);
            }
            secrets.extend(assemble::add_secrets(&mut flow, &DIALECT, &seen));
            if flow.target(Platform::Ios).is_some() || flow.target(Platform::Macos).is_some() {
                flow.runs_on = Some("macos");
            }
            flows.push(flow);
        }
    }
    if !skipped.is_empty() {
        let names: Vec<&str> = skipped.iter().map(String::as_str).collect();
        notes.add(
            NoteKind::Dropped,
            None,
            format!(
                "Lanes that neither build nor test are left out ({}). Run them with fastlane as before.",
                names.join(", ")
            ),
        );
    }
    notes.add(
        NoteKind::Check,
        None,
        "fastlane does not say when to build. Add `on` to a workflow to build on pushes, pull requests or tags; without it, builds start by hand.",
    );
    stores::note_secrets(&secrets, &BTreeSet::new(), notes);
    assemble::note_tools(&tools, notes);
    Ok((flows, files.into_iter().map(|file| file.path).collect()))
}

/// What steps that called fastlane settle for their workflow, to apply
/// once its targets are known.
#[derive(Debug, Default)]
pub struct Effects {
    plans: Vec<(Plan, bool, String)>,
    pub env: BTreeSet<String>,
}

impl Effects {
    pub fn apply(&self, flow: &mut Flow, notes: &mut Notes) -> BTreeSet<Platform> {
        let mut signs = BTreeSet::new();
        for (plan, kept, lane) in &self.plans {
            signs.extend(settle(flow, plan, *kept, lane, notes));
            if !kept {
                let patterns = plan.artifacts.clone();
                assemble::add_artifacts(flow, &patterns, notes);
            }
        }
        for name in &self.env {
            if flow.env_value(name).is_none() {
                flow.set_env(name, &format!("${{{{ secrets.{name} }}}}"));
            }
        }
        signs
    }
}

/// The words after `fastlane` when the command runs a lane.
fn lane_words(unit: &str) -> Option<(String, Vec<&str>)> {
    if unit.contains('\n') || unit.trim_start().starts_with('#') {
        return None;
    }
    let mut dir = String::new();
    let mut command = unit.trim();
    // `cd android && fastlane beta`
    while let Some((head, rest)) = command.split_once("&&") {
        let mut words = head.split_whitespace();
        if words.next() != Some("cd") {
            return None;
        }
        dir = join(&dir, words.next()?.trim_matches(['"', '\'']));
        command = rest.trim();
    }
    let words: Vec<&str> = command.split_whitespace().collect();
    let at = words.iter().position(|word| *word == "fastlane")?;
    if !matches!(&words[..at], [] | ["bundle", "exec"]) {
        return None;
    }
    let rest: Vec<&str> = words[at + 1..].to_vec();
    if rest.first().is_some_and(|word| {
        matches!(
            *word,
            "run"
                | "init"
                | "add_plugin"
                | "install_plugins"
                | "update_plugins"
                | "env"
                | "action"
                | "--version"
                | "-v"
        )
    }) {
        return None;
    }
    Some((dir, rest))
}

/// Looks up the lanes that steps of another CI call. A lane the import can
/// take apart replaces its `fastlane` command; any other is marked with
/// what it builds, so the step becomes that build.
pub fn expand(steps: Vec<RawStep>, files: &[Fastfile], effects: &mut Effects) -> Vec<RawStep> {
    if files.is_empty() {
        return steps;
    }
    let mut out = Vec::new();
    for mut step in steps {
        let script = crate::shell::dedent(&step.script);
        let units = crate::shell::units(&script);
        let lines: Vec<String> = match &units {
            Some(units) => units.clone(),
            None => script.lines().map(str::to_string).collect(),
        };
        let mut cwd = step.dir.clone().unwrap_or_default();
        let mut found = None;
        for (at, unit) in lines.iter().enumerate() {
            if let Some((dir, words)) = lane_words(unit) {
                let here = join(&cwd, &dir);
                let file = files.iter().find(|file| file.base == here).or(match files {
                    [only] => Some(only),
                    _ => None,
                });
                if let Some(file) = file
                    && let Some(lane) = file.named(&words)
                {
                    let options = words.iter().any(|word| word.contains(':'));
                    found = Some((at, file, lane, options));
                    break;
                }
            } else {
                let mut words = unit.split_whitespace();
                if words.next() == Some("cd")
                    && let Some(to) = words.next()
                    && words.next().is_none()
                {
                    cwd = join(&cwd, to.trim_matches(['"', '\'']));
                }
            }
        }
        let Some((at, file, lane, options)) = found else {
            out.push(step);
            continue;
        };
        let plan = file.plan(lane);
        let last = lines[at + 1..]
            .iter()
            .all(|line| line.trim().is_empty() || line.trim_start().starts_with('#'));
        let simple = plan.scripts.is_some() && units.is_some() && last && !options;
        if !simple {
            effects.env.extend(file.env.iter().cloned());
            step.builds.clone_from(&plan.builds);
            effects.plans.push((plan, true, lane.name.clone()));
            out.push(step);
            continue;
        }
        let before: Vec<&String> = lines[..at]
            .iter()
            .filter(|line| {
                !line.trim_start().starts_with("cd ") && !line.contains("bundle install")
            })
            .collect();
        if before
            .iter()
            .any(|line| !line.trim().is_empty() && !line.trim_start().starts_with('#'))
        {
            out.push(RawStep {
                script: lines[..at].join("\n"),
                ..step.clone()
            });
        }
        for script in plan.scripts.iter().flatten() {
            out.push(RawStep {
                name: script_name(script),
                script: script.clone(),
                ..RawStep::default()
            });
        }
        effects.plans.push((plan, false, lane.name.clone()));
    }
    out
}

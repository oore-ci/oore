//! What an import holds between reading another CI's setup and writing
//! `.oore.yaml`: workflows with their steps and targets, and the notes that
//! say what a person still has to do and what was left behind.

use std::collections::BTreeMap;

use serde::Serialize;

/// Where a setup came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Source {
    Codemagic,
    Bitrise,
    Github,
    Fastlane,
}

impl Source {
    pub const ALL: [Source; 4] = [
        Source::Codemagic,
        Source::Bitrise,
        Source::Github,
        Source::Fastlane,
    ];

    /// The name people know it by.
    pub fn title(self) -> &'static str {
        match self {
            Source::Codemagic => "Codemagic",
            Source::Bitrise => "Bitrise",
            Source::Github => "GitHub Actions",
            Source::Fastlane => "fastlane",
        }
    }

    /// The value of `--from`.
    pub fn key(self) -> &'static str {
        match self {
            Source::Codemagic => "codemagic",
            Source::Bitrise => "bitrise",
            Source::Github => "github",
            Source::Fastlane => "fastlane",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Platform {
    Android,
    Ios,
    Macos,
}

impl Platform {
    pub fn key(self) -> &'static str {
        match self {
            Platform::Android => "android",
            Platform::Ios => "ios",
            Platform::Macos => "macos",
        }
    }

    pub fn title(self) -> &'static str {
        match self {
            Platform::Android => "Android",
            Platform::Ios => "iOS",
            Platform::Macos => "macOS",
        }
    }
}

/// One command step of a workflow.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Step {
    pub name: String,
    pub run: String,
    /// A `.json` or `.xml` test report the step writes.
    pub test_report: Option<String>,
    /// The simulator or emulator it runs on, as the value of `device`.
    pub device: Option<String>,
}

/// A place in a workflow's step list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Item {
    Run(Step),
    /// Where the targets build.
    Build,
    /// A step that could not be carried over, kept in the file as a comment
    /// so its place and its commands are not lost.
    Left {
        name: String,
        run: String,
        why: String,
    },
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct Publish {
    pub play: Option<Play>,
    pub app_store: Option<AppStore>,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct Play {
    pub track: String,
    pub rollout: Option<f64>,
    pub draft: Option<bool>,
    pub in_app_update_priority: Option<u8>,
    pub listing_dir: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct AppStore {
    /// `true` sends the build to the App Store version, `false` to
    /// TestFlight.
    pub app_store: bool,
    pub groups: Vec<String>,
    pub submit_for_review: Option<bool>,
    pub phased_release: Option<bool>,
    pub release_type: Option<String>,
    pub earliest_release_date: Option<String>,
    pub cancel_previous_submission: Option<bool>,
    pub listing_dir: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct Target {
    pub build: String,
    pub artifacts: Vec<String>,
    pub publish: Publish,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Triggers {
    /// `Some(vec![])` is every branch.
    pub push: Option<Vec<String>>,
    pub pull_request: Option<Vec<String>>,
    pub tags: Vec<String>,
    pub paths: Vec<String>,
}

impl Triggers {
    pub fn is_empty(&self) -> bool {
        self.push.is_none() && self.pull_request.is_none() && self.tags.is_empty()
    }
}

/// One workflow of the file being written.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Flow {
    /// The workflow's key in `.oore.yaml`.
    pub name: String,
    /// What the other CI called it, when that differs from the key.
    pub title: Option<String>,
    pub on: Triggers,
    pub env: Vec<(String, String)>,
    pub items: Vec<Item>,
    /// In the order they build.
    pub targets: Vec<(Platform, Target)>,
    pub signing_android: Option<String>,
    pub signing_ios: Option<String>,
    /// The machine it ran on, when the setup said: `macos` or `linux`.
    pub runs_on: Option<&'static str>,
    pub flutter: Option<String>,
}

impl Flow {
    pub fn set_env(&mut self, name: &str, value: &str) {
        match self.env.iter_mut().find(|(key, _)| key == name) {
            Some(pair) => pair.1 = value.to_string(),
            None => self.env.push((name.to_string(), value.to_string())),
        }
    }

    pub fn env_value(&self, name: &str) -> Option<&str> {
        self.env
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
    }

    pub fn target(&self, platform: Platform) -> Option<&Target> {
        self.targets
            .iter()
            .find(|(key, _)| *key == platform)
            .map(|(_, target)| target)
    }

    pub fn target_mut(&mut self, platform: Platform) -> &mut Target {
        let at = match self.targets.iter().position(|(key, _)| *key == platform) {
            Some(at) => at,
            None => {
                self.targets.push((platform, Target::default()));
                self.targets.len() - 1
            }
        };
        &mut self.targets[at].1
    }

    pub fn steps(&self) -> impl Iterator<Item = &Step> {
        self.items.iter().filter_map(|item| match item {
            Item::Run(step) => Some(step),
            _ => None,
        })
    }
}

/// How much a note asks of the reader.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum NoteKind {
    /// Do this before the first build, or the build fails.
    Todo,
    /// Carried over, but changed on the way. Read it once.
    Check,
    /// Not carried over.
    Dropped,
    /// Left out because Oore does it by itself.
    Builtin,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Note {
    pub kind: NoteKind,
    /// The workflows it is about. Empty when it is about the whole file.
    pub workflows: Vec<String>,
    pub text: String,
    /// A command that does it, with `<...>` where the person fills in.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
}

/// The notes of one import. A note said twice is kept once.
#[derive(Debug, Default)]
pub struct Notes {
    list: Vec<Note>,
}

impl Notes {
    pub fn add(&mut self, kind: NoteKind, workflow: Option<&str>, text: impl Into<String>) {
        self.push(kind, workflow, text.into(), None);
    }

    pub fn command(
        &mut self,
        kind: NoteKind,
        workflow: Option<&str>,
        text: impl Into<String>,
        command: impl Into<String>,
    ) {
        self.push(kind, workflow, text.into(), Some(command.into()));
    }

    fn push(
        &mut self,
        kind: NoteKind,
        workflow: Option<&str>,
        text: String,
        command: Option<String>,
    ) {
        // The same thing in three workflows is one thing to do.
        if let Some(seen) = self
            .list
            .iter_mut()
            .find(|note| note.kind == kind && note.text == text && note.command == command)
        {
            match workflow {
                Some(workflow) if !seen.workflows.is_empty() => {
                    if !seen.workflows.iter().any(|name| name == workflow) {
                        seen.workflows.push(workflow.to_string());
                    }
                }
                _ => seen.workflows.clear(),
            }
            return;
        }
        self.list.push(Note {
            kind,
            workflows: workflow.map(str::to_string).into_iter().collect(),
            text,
            command,
        });
    }

    /// Takes over the notes of a workflow that made it into the file.
    pub fn merge(&mut self, other: Notes) {
        for note in other.list {
            match note.workflows.as_slice() {
                [] => self.push(note.kind, None, note.text, note.command),
                names => {
                    for name in names {
                        self.push(
                            note.kind,
                            Some(name),
                            note.text.clone(),
                            note.command.clone(),
                        );
                    }
                }
            }
        }
    }

    /// Forgets what was said about workflows that are not in the file.
    pub fn drop_workflows(&mut self, names: &[String]) {
        self.list.retain_mut(|note| {
            if note.workflows.is_empty() {
                return true;
            }
            note.workflows.retain(|name| !names.contains(name));
            !note.workflows.is_empty()
        });
    }

    pub fn into_sorted(mut self) -> Vec<Note> {
        self.list.sort_by_key(|note| note.kind);
        self.list
    }
}

/// The files of a repository that an import reads: path, relative to the
/// repository root with `/`, to text.
#[derive(Debug, Default, Clone)]
pub struct Repo {
    files: BTreeMap<String, String>,
}

impl Repo {
    pub fn add(&mut self, path: impl Into<String>, text: impl Into<String>) {
        self.files.insert(path.into(), text.into());
    }

    pub fn get(&self, path: &str) -> Option<&str> {
        self.files.get(path).map(String::as_str)
    }

    pub fn has(&self, path: &str) -> bool {
        self.files.contains_key(path)
    }

    /// Files right inside `dir`, with their paths.
    pub fn in_dir<'a>(&'a self, dir: &'a str) -> impl Iterator<Item = (&'a str, &'a str)> {
        self.files.iter().filter_map(move |(path, text)| {
            let rest = path.strip_prefix(dir)?.strip_prefix('/')?;
            (!rest.contains('/')).then_some((path.as_str(), text.as_str()))
        })
    }
}

/// A finished import.
#[derive(Debug)]
pub struct Imported {
    pub source: Source,
    /// The files it was read from.
    pub read: Vec<String>,
    pub flows: Vec<Flow>,
    pub notes: Vec<Note>,
    /// The `.oore.yaml` text. It has passed the runner's schema.
    pub yaml: String,
}

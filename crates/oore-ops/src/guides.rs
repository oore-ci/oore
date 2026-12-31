//! Short guides to one task each, built into the CLI and the daemon, so an
//! agent reads what it needs when it needs it and always for this version.
//!
//! They live in `contracts/guides`. A guide starts with its title and one
//! line that says what it is for. `[list_apps]` in it stands for that
//! operation, by tool name or operation ID, and each reader sees what it is
//! called where they are.

use std::sync::LazyLock;

use crate::contract;

/// One guide.
#[derive(Debug)]
pub struct Guide {
    pub topic: &'static str,
    pub title: &'static str,
    /// What it is for, in one line.
    pub about: &'static str,
    /// The whole text, title included.
    text: &'static str,
    /// Other words people look for it with.
    pub words: &'static str,
    /// The commands whose help points to it. The first match wins, so a
    /// guide to one command comes before a guide to its group.
    pub commands: &'static [&'static str],
}

macro_rules! guide {
    ($topic:literal, $words:literal, $commands:expr) => {
        guide(
            $topic,
            include_str!(concat!("../../../contracts/guides/", $topic, ".md")),
            $words,
            $commands,
        )
    };
}

/// Every guide, in the order of a new app's life.
pub static GUIDES: LazyLock<Vec<Guide>> = LazyLock::new(|| {
    vec![
        guide!(
            "first-build",
            "start begin setup new getting started onboarding source github gitlab connect",
            &["init", "setup", "install"]
        ),
        guide!(
            "docker",
            "container compose image linux server self host devops domain https mac runner",
            &["runner join", "runner invite"]
        ),
        guide!(
            "add-app",
            "new create project repository repo connect",
            &["app"]
        ),
        guide!(
            "switch-ci",
            "import migrate migration move convert codemagic bitrise github actions fastlane fastfile from another ci",
            &["import"]
        ),
        guide!(
            "pipeline-file",
            "oore.yaml yaml workflow steps config trigger schedule cron nightly push tag test flavor",
            &["pipeline"]
        ),
        guide!(
            "signing-android",
            "keystore jks key alias upload play aab",
            &["signing"]
        ),
        guide!(
            "signing-ios",
            "certificate p12 provisioning profile apple ipa",
            &["signing"]
        ),
        guide!(
            "secrets",
            "env environment variable password token dart define key",
            &["secret"]
        ),
        guide!(
            "store-google-play",
            "play store console service account json key track internal connect publish upload",
            &["store"]
        ),
        guide!(
            "store-app-store",
            "apple testflight app store connect key p8 issuer publish upload review",
            &["store"]
        ),
        guide!(
            "store-firebase",
            "crashlytics crash free firebase connect stability",
            &["store"]
        ),
        guide!(
            "testers",
            "install link phone device qa share beta download apk",
            &["tester", "artifact", "build share", "build install-link"]
        ),
        guide!(
            "releases",
            "ship publish deploy rollout track production play app store promote freeze rollback",
            &["release", "promote", "notes"]
        ),
        guide!(
            "fix-a-build",
            "failed error broken red log rerun retry stuck queued waiting",
            &["build"]
        ),
        guide!(
            "people",
            "invite user teammate colleague member role access permission add",
            &["user", "app member"]
        ),
        guide!(
            "notifications",
            "slack webhook email channel alert message notify",
            &[]
        ),
        guide!(
            "agents",
            "mcp token api script automation ci claude cursor service account",
            &["token", "mcp", "api", "login"]
        ),
        reference(
            "yaml-reference",
            "Pipeline file reference",
            "Every key of `.oore.yaml` version 2.",
            include_str!("../../../contracts/reference/oore-yaml-v2.mdx"),
            "schema key field option",
        ),
        reference(
            "webhooks",
            "Webhook reference",
            "What Oore sends to a webhook, event by event.",
            include_str!("../../../contracts/reference/webhooks.mdx"),
            "payload signature event",
        ),
    ]
});

fn guide(
    topic: &'static str,
    text: &'static str,
    words: &'static str,
    commands: &'static [&'static str],
) -> Guide {
    let mut lines = text.lines().filter(|line| !line.is_empty());
    Guide {
        topic,
        title: lines.next().unwrap_or_default().trim_start_matches("# "),
        about: lines.next().unwrap_or_default(),
        text,
        words,
        commands,
    }
}

/// A page of the docs, without its front matter.
fn reference(
    topic: &'static str,
    title: &'static str,
    about: &'static str,
    page: &'static str,
    words: &'static str,
) -> Guide {
    let text = page
        .strip_prefix("---")
        .and_then(|rest| rest.split_once("\n---"))
        .map_or(page, |(_, body)| body)
        .trim_start();
    Guide {
        topic,
        title,
        about,
        text,
        words,
        commands: &[],
    }
}

pub fn find(topic: &str) -> Option<&'static Guide> {
    GUIDES.iter().find(|guide| guide.topic == topic)
}

/// The guides that belong to a command, such as `signing add`: those that
/// name the longest part of it.
pub fn of_command(command: &str) -> Vec<&'static Guide> {
    let mut part = command;
    loop {
        let found: Vec<&Guide> = GUIDES
            .iter()
            .filter(|guide| guide.commands.contains(&part))
            .collect();
        if !found.is_empty() {
            return found;
        }
        match part.rsplit_once(' ') {
            Some((shorter, _)) => part = shorter,
            None => return Vec::new(),
        }
    }
}

impl Guide {
    /// The text for one reader. `tool` turns the name of a shared operation
    /// into what this reader calls it, `api` does so for any other operation
    /// of the API.
    pub fn text(
        &self,
        tool: impl Fn(&crate::Meta) -> String,
        api: impl Fn(&contract::Operation) -> String,
    ) -> String {
        crate::op::fill_names(self.text, |name| {
            crate::find(name)
                .map(|entry| tool(&entry.meta))
                .or_else(|| contract::operation(name).map(&api))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn guides_are_short_and_say_what_they_are_for() {
        for guide in GUIDES.iter() {
            assert!(!guide.title.is_empty() && !guide.about.is_empty());
            assert!(guide.about.len() <= 120, "{}: {}", guide.topic, guide.about);
        }
        for guide in GUIDES.iter().filter(|guide| guide.text.starts_with("# ")) {
            assert!(guide.text.len() <= 4_000, "{} is too long", guide.topic);
        }
        for file in std::fs::read_dir("../../contracts/guides").unwrap() {
            let name = file.unwrap().file_name().into_string().unwrap();
            let topic = name.trim_end_matches(".md");
            assert!(find(topic).is_some(), "add {topic} to GUIDES");
        }
    }

    #[test]
    fn guides_name_operations_that_exist() {
        for guide in GUIDES.iter().filter(|guide| guide.text.starts_with("# ")) {
            let text = guide.text(|meta| meta.tool.to_string(), |api| api.id.clone());
            let unknown: Vec<&str> = text
                .match_indices("`[")
                .map(|(at, _)| text[at..].lines().next().unwrap_or_default())
                .collect();
            assert!(unknown.is_empty(), "{}: {unknown:?}", guide.topic);
        }
    }

    #[test]
    fn a_command_finds_its_guides() {
        let topics = |command| {
            of_command(command)
                .iter()
                .map(|guide| guide.topic)
                .collect::<Vec<_>>()
        };
        assert_eq!(topics("signing add"), ["signing-android", "signing-ios"]);
        assert_eq!(topics("build share"), ["testers"]);
        assert_eq!(topics("build why"), ["fix-a-build"]);
        assert!(topics("version").is_empty());
    }
}

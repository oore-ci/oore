//! The release notes of an app version.

use oore_contract::{ReleaseNotesLocale, UpdateVersionReleaseNotesRequest, VersionReleaseNotes};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::api::{Method, OpError, Request};
use crate::args::Id;
use crate::{Command, Cx, Effect, Meta, Op, app};

fn no_files(_: &str) -> Result<ReleaseNotesLocale, String> {
    Err("the command reads the notes itself".into())
}

#[derive(Debug, clap::Args, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SetReleaseNotes {
    /// App the version belongs to. Takes a name or an ID.
    #[arg(long = "app", alias = "project", value_name = "APP")]
    pub app: Id,

    /// App version, as in pubspec.yaml without the +build number, such as
    /// 2.5.1.
    #[arg(long = "version", value_name = "VERSION")]
    pub version_name: Id,

    /// The notes, in the default language (en-US unless the pipeline says
    /// otherwise).
    #[arg(long)]
    pub text: String,

    /// Notes in other languages. Replaces the languages saved before.
    #[arg(long = "locale", value_parser = no_files)]
    #[serde(default)]
    pub locales: Vec<ReleaseNotesLocale>,
}

/// Which notes were saved. The agent just wrote the text, so it is left out.
#[derive(Debug, Serialize, JsonSchema)]
pub struct SavedNotesView {
    pub project_id: String,
    pub version_name: String,
    pub languages: Vec<String>,
    pub updated_at: i64,
}

impl Op for SetReleaseNotes {
    const META: Meta = Meta {
        tool: "set_release_notes",
        command: Command::Is("notes set"),
        title: "Set release notes",
        about: "Write the release notes of an app version.",
        for_agents: "Testers and the stores get them. Replaces the saved text.",
        calls: &["get_project", "list_projects", "update_release_notes"],
        effect: Effect::Build,
        destructive: false,
        idempotent: true,
    };
    type Out = VersionReleaseNotes;
    type View = SavedNotesView;

    async fn run(&self, cx: &Cx<'_>) -> Result<VersionReleaseNotes, OpError> {
        let app = app::resolve(cx.api, self.app.as_str()).await?;
        let version = self.version_name.as_str();
        let path = ["v1", "projects", &app.id, "release-notes", version];
        let request = Request::new(Method::Put, &path, "release notes update").body(
            &UpdateVersionReleaseNotesRequest {
                text: self.text.trim().to_string(),
                locales: self.locales.clone(),
            },
        );
        cx.api.read(request).await
    }

    fn view(&self, out: VersionReleaseNotes) -> SavedNotesView {
        SavedNotesView {
            project_id: out.project_id,
            version_name: out.version_name,
            languages: out.locales.into_iter().map(|notes| notes.locale).collect(),
            updated_at: out.updated_at,
        }
    }

    fn text(&self, out: &VersionReleaseNotes) -> String {
        format!(
            "Saved the release notes for {}. Every build of it, and its next store upload or \
             promotion, uses them.\n",
            out.version_name
        )
    }
}

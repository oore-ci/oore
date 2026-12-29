//! The files a build made, and links that install them.

use oore_contract::{
    Artifact, ArtifactInstallLinkResponse, ArtifactInstallPlatform, ListArtifactsResponse,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::{calls_to_find_a_build, resolve};
use crate::api::{OpError, Request};
use crate::args::Id;
use crate::text::{human_size, render_table};
use crate::{Command, Cx, Effect, Meta, Op};

#[derive(Debug, clap::Args, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ListArtifacts {
    /// The build: its ID, its number as Oore shows it (12, or Kite#12 when
    /// several apps have one), or latest.
    #[arg(value_name = "BUILD")]
    pub build_id: Id,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct ArtifactsView {
    pub artifacts: Vec<ArtifactView>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct ArtifactView {
    pub id: String,
    pub name: String,
    pub artifact_type: String,
    pub file_size: Option<i64>,
    pub state: String,
    pub expires_at: Option<i64>,
}

impl Op for ListArtifacts {
    const META: Meta = Meta {
        tool: "list_artifacts",
        command: Command::Is("build artifacts"),
        title: "List build artifacts",
        about: "List the files a build made.",
        for_agents: "",
        calls: calls_to_find_a_build!["list_artifacts"],
        effect: Effect::Read,
        destructive: false,
        idempotent: true,
    };
    type Out = ListArtifactsResponse;
    type View = ArtifactsView;

    async fn run(&self, cx: &Cx<'_>) -> Result<Self::Out, OpError> {
        list(cx, &self.build_id).await
    }

    fn view(&self, out: Self::Out) -> ArtifactsView {
        ArtifactsView {
            artifacts: out
                .artifacts
                .into_iter()
                .map(|artifact| ArtifactView {
                    id: artifact.id,
                    name: artifact.name,
                    artifact_type: artifact.artifact_type,
                    file_size: artifact.file_size,
                    state: artifact.state,
                    expires_at: artifact.expires_at,
                })
                .collect(),
        }
    }

    fn text(&self, out: &Self::Out) -> String {
        if out.artifacts.is_empty() {
            return "This build has no files.\n".into();
        }
        let rows: Vec<Vec<String>> = out
            .artifacts
            .iter()
            .map(|artifact| {
                vec![
                    artifact.id.clone(),
                    artifact.name.clone(),
                    artifact.artifact_type.clone(),
                    human_size(artifact.file_size),
                    artifact.state.clone(),
                ]
            })
            .collect();
        render_table(&["ID", "NAME", "TYPE", "SIZE", "STATE"], &rows)
    }
}

async fn list(cx: &Cx<'_>, build: &Id) -> Result<ListArtifactsResponse, OpError> {
    let path = ["v1", "builds", &resolve(cx, build).await?, "artifacts"];
    cx.api.read(Request::get(&path, "artifact listing")).await
}

#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema, clap::ValueEnum,
)]
#[serde(rename_all = "snake_case")]
pub enum InstallPlatform {
    Android,
    Ios,
}

#[derive(Debug, clap::Args, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct GetInstallLinks {
    /// The build to install: its ID, number (12 or Kite#12) or latest.
    #[arg(value_name = "BUILD")]
    pub build_id: Id,

    /// Which app to link to when the build made both.
    #[arg(long, value_enum)]
    pub platform: Option<InstallPlatform>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct InstallLinks {
    pub links: Vec<InstallLink>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct InstallLink {
    pub artifact_id: String,
    pub download_url: String,
    pub expires_at: i64,
    pub install_url: String,
    pub manifest_url: Option<String>,
    pub name: String,
    pub platform: ArtifactInstallPlatform,
}

impl Op for GetInstallLinks {
    const META: Meta = Meta {
        tool: "get_install_link",
        command: Command::Is("build install-link"),
        title: "Get an install link",
        about: "Make a link to install the build on a phone.",
        for_agents: "Anyone who has the link can use it until it expires.",
        calls: calls_to_find_a_build!["list_artifacts", "create_artifact_install_link"],
        effect: Effect::Link,
        destructive: false,
        idempotent: false,
    };
    type Out = InstallLinks;
    type View = InstallLinks;

    async fn run(&self, cx: &Cx<'_>) -> Result<InstallLinks, OpError> {
        let files = list(cx, &self.build_id).await?.artifacts;
        let mut candidates: Vec<&Artifact> =
            files.iter().filter(|file| self.installs(file)).collect();
        // When none is marked available yet, let the daemon say why.
        if candidates.iter().any(|file| file.state == "available") {
            candidates.retain(|file| file.state == "available");
        }
        if candidates.is_empty() {
            return Err(
                OpError::not_found("this build has no app to install (an APK or IPA)")
                    .with_hint("See its files with [list_artifacts]."),
            );
        }
        let mut links = Vec::new();
        for file in candidates {
            let path = ["v1", "artifacts", &file.id, "install-link"];
            let link: ArtifactInstallLinkResponse =
                cx.api.read(Request::post(&path, "install link")).await?;
            links.push(InstallLink {
                artifact_id: file.id.clone(),
                name: file.name.clone(),
                platform: link.platform,
                install_url: link.install_url,
                download_url: link.download_url,
                manifest_url: link.manifest_url,
                expires_at: link.expires_at,
            });
        }
        Ok(InstallLinks { links })
    }

    fn view(&self, out: InstallLinks) -> InstallLinks {
        out
    }

    fn text(&self, out: &InstallLinks) -> String {
        out.links
            .iter()
            .map(|link| {
                let platform = match link.platform {
                    ArtifactInstallPlatform::Android => "android",
                    ArtifactInstallPlatform::Ios => "ios",
                };
                format!("{} ({platform}): {}\n", link.name, link.install_url)
            })
            .collect()
    }
}

impl GetInstallLinks {
    /// Whether a phone of the platform asked for (any when none is) installs
    /// this file.
    fn installs(&self, file: &Artifact) -> bool {
        match file.artifact_type.as_str() {
            "apk" => self.platform != Some(InstallPlatform::Ios),
            "ipa" => self.platform != Some(InstallPlatform::Android),
            _ => false,
        }
    }
}

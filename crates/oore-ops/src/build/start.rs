//! Start, stop and repeat builds.

use oore_contract::{
    Build, BuildPlatform, CancelBuildResponse, CreateBuildRequest, CreateBuildResponse,
    ReleaseStore, RerunBuildResponse, RetryBuildStepRequest, SendBuildRequest,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::{calls_to_find_a_build, headline, resolve, resolve_to_end};
use crate::api::{OpError, Request};
use crate::args::Id;
use crate::pipeline::{self, calls_to_find_a_pipeline};
use crate::text::filled;
use crate::{Command, Cx, Effect, Meta, Op};

/// A build that was started or stopped.
#[derive(Debug, Serialize, JsonSchema)]
pub struct ChangedBuildView {
    pub build: ChangedBuild,
    pub next: Option<&'static str>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct ChangedBuild {
    pub id: String,
    pub build_number: i64,
    pub status: String,
    pub workflow: Option<String>,
    pub branch: Option<String>,
    pub commit_sha: Option<String>,
}

impl From<Build> for ChangedBuild {
    fn from(build: Build) -> Self {
        Self {
            id: build.id,
            build_number: build.build_number,
            status: build.status,
            workflow: build.workflow,
            branch: build.branch,
            commit_sha: build.commit_sha,
        }
    }
}

impl ChangedBuildView {
    fn started(build: Build) -> Self {
        Self {
            build: build.into(),
            next: Some("Call wait_for_build with this build's id to follow it."),
        }
    }
}

/// Reads a `--platform` value.
pub fn platform(value: &str) -> Result<BuildPlatform, String> {
    [
        BuildPlatform::Android,
        BuildPlatform::Ios,
        BuildPlatform::Macos,
    ]
    .into_iter()
    .find(|platform| platform.as_str().eq_ignore_ascii_case(value.trim()))
    .ok_or_else(|| "use android, ios or macos".to_string())
}

#[derive(Debug, clap::Args, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RunBuild {
    /// Pipeline to build, by name (Kite/Android) or ID. May be left out when
    /// the app has only one.
    #[arg(long)]
    pub pipeline: Option<Id>,

    /// App the pipeline belongs to, by name or ID, when its name is not
    /// unique.
    #[arg(long = "app", alias = "project", value_name = "APP")]
    pub app: Option<Id>,

    /// `.oore.yaml` version 2 workflow to build. Defaults to the pipeline's
    /// default workflow, then the file's only workflow.
    #[arg(long)]
    pub workflow: Option<String>,

    /// Branch to build. Defaults to the project's default branch.
    #[arg(long)]
    pub branch: Option<String>,

    /// Exact commit to build. Overrides the branch head.
    #[arg(long = "commit", value_name = "COMMIT")]
    pub commit_sha: Option<String>,

    /// Build only `android`, `ios` or `macos`. Repeat for several.
    #[arg(long = "platform", value_name = "PLATFORM", value_parser = platform)]
    #[serde(default)]
    pub platforms: Vec<BuildPlatform>,

    /// Release notes for the app version this build makes. Its other builds,
    /// testers and the stores get them too, unless the repository's
    /// CHANGELOG.md already has notes.
    #[arg(long = "notes", value_name = "TEXT")]
    pub store_notes: Option<String>,

    /// Rehearse the release: build, sign and let the stores check it, but
    /// submit nothing.
    #[arg(long)]
    #[serde(default)]
    pub rehearsal: bool,

    /// Send the same key when retrying, so it runs once.
    #[arg(long, value_name = "KEY")]
    pub idempotency_key: Option<String>,
}

#[derive(Debug, Serialize)]
#[serde(transparent)]
pub struct QueuedBuild {
    pub build: Build,
    #[serde(skip)]
    pub pipeline: String,
}

impl RunBuild {
    fn request(&self, pipeline_id: String) -> CreateBuildRequest {
        let text = |value: &Option<String>| filled(value.as_deref()).map(str::to_string);
        CreateBuildRequest {
            pipeline_id,
            platforms: (!self.platforms.is_empty()).then(|| self.platforms.clone()),
            branch: text(&self.branch),
            commit_sha: text(&self.commit_sha),
            trigger_ref: text(&self.branch),
            changelog: None,
            store_notes: text(&self.store_notes),
            workflow: text(&self.workflow),
            rehearsal: self.rehearsal.then_some(true),
        }
    }
}

impl Op for RunBuild {
    const META: Meta = Meta {
        tool: "run_build",
        command: Command::Is("build run"),
        title: "Start a build",
        about: "Queue a build of a pipeline, optionally naming its workflow.",
        for_agents: "Answers at once; then call wait_for_build.",
        calls: calls_to_find_a_pipeline!["create_build"],
        effect: Effect::Build,
        destructive: false,
        idempotent: false,
    };
    type Out = QueuedBuild;
    type View = ChangedBuildView;

    async fn run(&self, cx: &Cx<'_>) -> Result<QueuedBuild, OpError> {
        // Builds are created under the pipeline's app.
        let pipeline = pipeline::choose(cx, self.pipeline.as_ref(), self.app.as_ref()).await?;
        let path = ["v1", "projects", &pipeline.project_id, "builds"];
        let request = Request::post(&path, "build request")
            .body(&self.request(pipeline.id))
            .once(self.idempotency_key.as_deref());
        let created: CreateBuildResponse = cx.api.read(request).await?;
        Ok(QueuedBuild {
            build: created.build,
            pipeline: pipeline.name,
        })
    }

    fn view(&self, out: QueuedBuild) -> ChangedBuildView {
        ChangedBuildView::started(out.build)
    }

    fn text(&self, out: &QueuedBuild) -> String {
        let build = &out.build;
        let kind = if build.rehearsal {
            "rehearsal"
        } else {
            "build"
        };
        let mut text = format!("Queued {kind} #{} of {}", build.build_number, out.pipeline);
        if let Some(workflow) = &build.workflow {
            text.push_str(&format!(", workflow {workflow}"));
        }
        if let Some(reference) = build.branch.as_deref().or(build.commit_sha.as_deref()) {
            text.push_str(&format!(", on {reference}"));
        }
        text.push_str(&format!("\nBuild id: {}\n", build.id));
        text.push_str(&super::held_line(build).unwrap_or_default());
        if build.rehearsal {
            text.push_str("Nothing is submitted. See what the stores said on the build page.\n");
        }
        text
    }
}

#[derive(Debug, clap::Args, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CancelBuild {
    /// The build: its ID, its number as Oore shows it (12, or Kite#12 when
    /// several apps have one), or latest.
    #[arg(value_name = "BUILD")]
    pub build_id: Id,
}

impl Op for CancelBuild {
    const META: Meta = Meta {
        tool: "cancel_build",
        command: Command::Is("build cancel"),
        title: "Cancel a build",
        about: "Stop a queued or running build.",
        for_agents: "",
        calls: calls_to_find_a_build!["cancel_build"],
        effect: Effect::Build,
        destructive: true,
        idempotent: true,
    };
    type Out = Build;
    type View = ChangedBuildView;

    async fn run(&self, cx: &Cx<'_>) -> Result<Build, OpError> {
        let path = [
            "v1",
            "builds",
            &resolve_to_end(cx, &self.build_id).await?,
            "cancel",
        ];
        let answer: CancelBuildResponse = cx.api.read(Request::post(&path, "cancel")).await?;
        Ok(answer.build)
    }

    fn view(&self, out: Build) -> ChangedBuildView {
        ChangedBuildView {
            build: out.into(),
            next: None,
        }
    }

    fn text(&self, out: &Build) -> String {
        format!("{}\n", headline(out))
    }
}

#[derive(Debug, clap::Args, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RerunBuild {
    /// The build: its ID, its number as Oore shows it (12, or Kite#12 when
    /// several apps have one), or latest.
    #[arg(value_name = "BUILD")]
    pub build_id: Id,

    /// Send the same key when retrying, so it runs once.
    #[arg(long, value_name = "KEY")]
    pub idempotency_key: Option<String>,
}

impl Op for RerunBuild {
    const META: Meta = Meta {
        tool: "rerun_build",
        command: Command::Is("build rerun"),
        title: "Re-run a build",
        about: "Start a new build of the same commit and settings.",
        for_agents: "",
        calls: calls_to_find_a_build!["rerun_build"],
        effect: Effect::Build,
        destructive: false,
        idempotent: false,
    };
    type Out = Build;
    type View = ChangedBuildView;

    async fn run(&self, cx: &Cx<'_>) -> Result<Build, OpError> {
        let path = ["v1", "builds", &resolve(cx, &self.build_id).await?, "rerun"];
        let request = Request::post(&path, "re-run").once(self.idempotency_key.as_deref());
        let answer: RerunBuildResponse = cx.api.read(request).await?;
        Ok(answer.build)
    }

    fn view(&self, out: Build) -> ChangedBuildView {
        ChangedBuildView::started(out)
    }

    fn text(&self, out: &Build) -> String {
        format!(
            "Queued build #{} as a re-run\nBuild id: {}\n",
            out.build_number, out.id
        )
    }
}

#[derive(Debug, clap::Args, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RetryStep {
    /// The build whose step to run again: its ID, number (12 or Kite#12) or
    /// latest.
    #[arg(value_name = "BUILD")]
    pub build_id: Id,

    /// Step to run again, such as publish-play or publish-app-store.
    #[arg(long)]
    pub step: Id,

    /// Send the same key when retrying, so it runs once.
    #[arg(long, value_name = "KEY")]
    pub idempotency_key: Option<String>,
}

impl Op for RetryStep {
    const META: Meta = Meta {
        tool: "retry_step",
        command: Command::Is("build retry-step"),
        title: "Retry a step",
        about: "Run one step of a finished build again, such as a store upload.",
        for_agents: "retryable_steps of get_build lists the steps that can.",
        calls: calls_to_find_a_build!["retry_build_step"],
        effect: Effect::Build,
        destructive: false,
        idempotent: false,
    };
    type Out = Build;
    type View = ChangedBuildView;

    async fn run(&self, cx: &Cx<'_>) -> Result<Build, OpError> {
        let path = [
            "v1",
            "builds",
            &resolve(cx, &self.build_id).await?,
            "retry-step",
        ];
        let request = Request::post(&path, "step retry")
            .body(&RetryBuildStepRequest {
                step: self.step.as_str().to_string(),
            })
            .once(self.idempotency_key.as_deref());
        let answer: RerunBuildResponse = cx.api.read(request).await?;
        Ok(answer.build)
    }

    fn view(&self, out: Build) -> ChangedBuildView {
        ChangedBuildView::started(out)
    }

    fn text(&self, out: &Build) -> String {
        format!(
            "Queued build #{} to run {} again\nBuild id: {}\n",
            out.build_number,
            self.step.as_str(),
            out.id
        )
    }
}

#[derive(Debug, clap::Args, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SendBuild {
    /// The finished build to send: its ID, number (12 or Kite#12) or latest.
    #[arg(value_name = "BUILD")]
    pub build_id: Id,

    /// Where it goes. Google Play: internal, closed, open, production or a
    /// custom track. Apple: testflight or app_store.
    #[arg(long = "to", value_name = "TRACK")]
    pub track: Id,

    /// TestFlight group that gets the build. Repeat for more.
    #[arg(long = "group", value_name = "NAME")]
    #[serde(default)]
    pub testflight_groups: Vec<String>,

    /// Google Play: the percent of users who get it first, on production and
    /// open testing.
    #[arg(long, value_name = "PERCENT")]
    pub rollout: Option<f64>,

    /// Google Play: leave the release as a draft for someone to start.
    #[arg(long)]
    #[serde(default)]
    pub draft: bool,

    /// Send the same key when retrying, so it runs once.
    #[arg(long, value_name = "KEY")]
    pub idempotency_key: Option<String>,
}

impl SendBuild {
    /// The Apple names are fixed, so any other track is Google Play's.
    fn destination(&self) -> (ReleaseStore, String) {
        let track = self.track.as_str();
        match track.to_ascii_lowercase().replace(['-', ' '], "_").as_str() {
            "testflight" => (ReleaseStore::AppStore, "testflight".to_string()),
            "app_store" | "appstore" => (ReleaseStore::AppStore, "app_store".to_string()),
            _ => (ReleaseStore::GooglePlay, track.to_string()),
        }
    }
}

impl Op for SendBuild {
    const META: Meta = Meta {
        tool: "send_build",
        command: Command::Is("build send"),
        title: "Send a build to a store",
        about: "Send a finished build to Google Play, TestFlight or the App Store.",
        for_agents: "It uploads the files the build stored, so nothing is built again and the \
                     pipeline file needs no publish step. Production, open testing and the App \
                     Store reach the public and need release_manage: ask the user first.",
        calls: calls_to_find_a_build!["send_build"],
        effect: Effect::Build,
        destructive: true,
        idempotent: false,
    };
    type Out = Build;
    type View = ChangedBuildView;

    async fn run(&self, cx: &Cx<'_>) -> Result<Build, OpError> {
        let path = ["v1", "builds", &resolve(cx, &self.build_id).await?, "send"];
        let (store, track) = self.destination();
        let request = Request::post(&path, "send")
            .body(&SendBuildRequest {
                store,
                track,
                testflight_groups: self.testflight_groups.clone(),
                draft: self.draft,
                rollout_percent: self.rollout,
            })
            .once(self.idempotency_key.as_deref());
        let answer: RerunBuildResponse = cx.api.read(request).await?;
        Ok(answer.build)
    }

    fn view(&self, out: Build) -> ChangedBuildView {
        ChangedBuildView::started(out)
    }

    fn text(&self, out: &Build) -> String {
        format!(
            "Queued build #{} to send it to {}\nBuild id: {}\n",
            out.build_number,
            self.destination().1,
            out.id
        )
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn request(flags: &[&str]) -> Result<serde_json::Value, clap::Error> {
        #[derive(clap::Parser)]
        struct Wrapper {
            #[command(flatten)]
            op: RunBuild,
        }
        use clap::Parser;
        let op =
            Wrapper::try_parse_from(["oore", "--pipeline", " pipe-1 "].iter().chain(flags))?.op;
        assert_eq!(op.pipeline.as_ref().map(Id::as_str), Some("pipe-1"));
        Ok(serde_json::to_value(op.request("pl1".into())).unwrap())
    }

    #[test]
    fn it_asks_for_the_named_workflow_and_platforms() {
        let flags = "--workflow release --branch main --platform iOS --platform android";
        assert_eq!(
            request(&flags.split(' ').collect::<Vec<_>>()).unwrap(),
            json!({
                "pipeline_id": "pl1",
                "workflow": "release",
                "branch": "main",
                "trigger_ref": "main",
                "platforms": ["ios", "android"],
            })
        );
        // Nothing named: the daemon picks the default workflow and branch.
        assert_eq!(request(&[]).unwrap(), json!({"pipeline_id": "pl1"}));
        assert_eq!(request(&["--rehearsal"]).unwrap()["rehearsal"], true);
        let error = request(&["--platform", "windows"]).unwrap_err();
        assert!(error.to_string().contains("use android, ios or macos"));
    }
}

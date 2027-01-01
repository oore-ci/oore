use oore_contract::{BuildStatus, ListBuildsResponse};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::view::BuildRow;
use crate::api::{OpError, Request};
use crate::args::{Bounded, Id, Since};
use crate::pipeline::calls_to_find_a_pipeline;
use crate::text::{ago, filled, render_table, short_sha};
use crate::{Command, Cx, Effect, Meta, Op, app, pipeline};

#[derive(Debug, clap::Args, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ListBuilds {
    /// Only this app's builds. Takes a name or an ID.
    #[arg(long = "app", alias = "project", value_name = "APP")]
    pub app: Option<Id>,

    /// Only this pipeline's builds. Takes a name or an ID.
    #[arg(long)]
    pub pipeline: Option<Id>,

    /// Only builds of this branch.
    #[arg(long)]
    pub branch: Option<String>,

    /// Only builds with this status, such as failed or running.
    #[arg(long)]
    pub status: Option<BuildStatus>,

    /// Only builds of this `.oore.yaml` workflow.
    #[arg(long)]
    pub workflow: Option<String>,

    /// Only builds of this commit, by full SHA or prefix.
    #[arg(long = "commit", value_name = "SHA")]
    pub commit_sha: Option<String>,

    /// Only builds started this way: manual, api, schedule, push,
    /// pull_request or tag_push. Separate several with commas.
    #[arg(long)]
    pub trigger: Option<String>,

    /// Only builds this person started, by email, or by name for a push.
    #[arg(long)]
    pub actor: Option<String>,

    /// Only builds created since then: how long ago, such as 12h or 7d, or a
    /// day in UTC, such as 2026-12-31.
    #[arg(long, value_name = "WHEN")]
    pub since: Option<Since>,

    /// Only builds created before then, written like --since.
    #[arg(long, value_name = "WHEN")]
    pub before: Option<Since>,

    /// Only builds you started and those of apps you pinned.
    #[arg(long)]
    #[serde(default)]
    pub mine: bool,

    /// How many builds to list, newest first.
    #[arg(long, default_value_t)]
    #[serde(default)]
    pub limit: Bounded<1, 200, 20>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct BuildsView {
    pub builds: Vec<BuildRow>,
    /// How many there are without the limit.
    pub total: i64,
}

impl Op for ListBuilds {
    const META: Meta = Meta {
        tool: "list_builds",
        command: Command::Is("build list"),
        title: "List builds",
        about: "List builds, newest first, with the ID first.",
        for_agents: "",
        calls: calls_to_find_a_pipeline!["list_builds"],
        effect: Effect::Read,
        destructive: false,
        idempotent: true,
    };
    type Out = ListBuildsResponse;
    type View = BuildsView;

    async fn run(&self, cx: &Cx<'_>) -> Result<Self::Out, OpError> {
        let app = app::resolve_id(cx.api, self.app.as_ref()).await?;
        let pipeline = match &self.pipeline {
            Some(value) => Some(
                pipeline::resolve(cx.api, value.as_str(), app.as_deref())
                    .await?
                    .id,
            ),
            None => None,
        };
        let commit = filled(self.commit_sha.as_deref()).map(str::to_ascii_lowercase);
        let now = chrono::Utc::now().timestamp();
        let since = self.since.as_ref().map(|at| at.unix(now));
        let before = self.before.as_ref().map(|at| at.unix(now));
        if let (Some(since), Some(before)) = (since, before)
            && since >= before
        {
            let message = "`since` must be earlier than `before`";
            return Err(OpError::new("invalid_input", message));
        }
        let request = Request::get(&["v1", "builds"], "build listing")
            .query("limit", self.limit)
            .maybe("project_id", app)
            .maybe("pipeline_id", pipeline)
            .maybe("branch", filled(self.branch.as_deref()))
            .maybe("status", self.status)
            .maybe("workflow", filled(self.workflow.as_deref()))
            .maybe("commit_sha", commit.as_deref())
            .maybe("trigger", filled(self.trigger.as_deref()))
            .maybe("actor", filled(self.actor.as_deref()))
            .maybe("created_after", since)
            .maybe("created_before", before)
            .maybe("mine", self.mine.then_some(true));
        let mut found: ListBuildsResponse = cx.api.read(request).await?;
        // A daemon without `commit_sha` ignores it; filter here too.
        if let Some(commit) = commit {
            found.builds.retain(|build| {
                let sha = build.commit_sha.as_deref().unwrap_or_default();
                sha.to_ascii_lowercase().starts_with(&commit)
            });
        }
        Ok(found)
    }

    fn view(&self, out: Self::Out) -> BuildsView {
        BuildsView {
            builds: out.builds.into_iter().map(BuildRow::from).collect(),
            total: out.total,
        }
    }

    fn text(&self, out: &Self::Out) -> String {
        if out.builds.is_empty() {
            return "No builds.\n".into();
        }
        let rows: Vec<Vec<String>> = out
            .builds
            .iter()
            .map(|build| {
                let context = build.context.as_ref();
                vec![
                    build.id.clone(),
                    context
                        .and_then(|context| context.project_name.clone())
                        .unwrap_or_default(),
                    format!("#{}", build.build_number),
                    build.status.replace('_', " "),
                    context
                        .and_then(|context| context.pipeline_name.clone())
                        .unwrap_or_default(),
                    build.branch.clone().unwrap_or_default(),
                    short_sha(build.commit_sha.as_deref()),
                    ago(build.created_at),
                ]
            })
            .collect();
        let header = [
            "ID", "APP", "BUILD", "STATUS", "PIPELINE", "BRANCH", "COMMIT", "CREATED",
        ];
        render_table(&header, &rows)
    }
}

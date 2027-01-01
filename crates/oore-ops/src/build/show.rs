use oore_contract::BuildDetailResponse;
use schemars::JsonSchema;
use serde::Deserialize;

use super::{calls_to_find_a_build, headline, resolve, view::BuildView};
use crate::api::{OpError, Request};
use crate::args::Id;
use crate::text::{ago, short_sha};
use crate::{Command, Cx, Effect, Meta, Op};

#[derive(Debug, clap::Args, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ShowBuild {
    /// The build: its ID, its number as Oore shows it (12, or Kite#12 when
    /// several apps have one), or latest.
    #[arg(value_name = "BUILD")]
    pub build_id: Id,
}

impl Op for ShowBuild {
    const META: Meta = Meta {
        tool: "get_build",
        command: Command::Is("build show"),
        title: "Get a build",
        about: "Show one build: status, commit, version, steps and store release.",
        for_agents: "",
        calls: calls_to_find_a_build!["get_build"],
        effect: Effect::Read,
        destructive: false,
        idempotent: true,
    };
    type Out = BuildDetailResponse;
    type View = BuildView;

    async fn run(&self, cx: &Cx<'_>) -> Result<Self::Out, OpError> {
        let build = resolve(cx, &self.build_id).await?;
        cx.api
            .read(Request::get(&["v1", "builds", &build], "build lookup"))
            .await
    }

    fn view(&self, out: Self::Out) -> BuildView {
        BuildView {
            queue: out.queue,
            retryable_steps: out.retryable_steps,
            ..out.build.into()
        }
    }

    fn text(&self, out: &Self::Out) -> String {
        render(out)
    }
}

fn render(detail: &BuildDetailResponse) -> String {
    let build = &detail.build;
    let mut out = format!("{}\n", headline(build));
    let mut field = |label: &str, value: Option<String>| {
        if let Some(value) = value.filter(|value| !value.is_empty()) {
            out.push_str(&format!("  {label:<9} {value}\n"));
        }
    };
    let context = build.context.as_ref();
    field("ID", Some(build.id.clone()));
    field("App", context.and_then(|c| c.project_name.clone()));
    field("Pipeline", context.and_then(|c| c.pipeline_name.clone()));
    field("Workflow", build.workflow.clone());
    field("Branch", build.branch.clone());
    field(
        "Commit",
        build
            .commit_sha
            .as_deref()
            .map(|sha| match &build.commit_title {
                Some(title) => format!("{} {title}", short_sha(Some(sha))),
                None => short_sha(Some(sha)),
            }),
    );
    field(
        "Version",
        build
            .version_name
            .as_deref()
            .map(|name| match build.version_code {
                Some(code) => format!("{name} ({code})"),
                None => name.to_string(),
            }),
    );
    field("Started by", build.trigger_actor.clone());
    field("Runner", context.and_then(|c| c.runner_name.clone()));
    field("Created", Some(ago(build.created_at)));
    if let Some(steps) = build
        .step_results
        .as_ref()
        .filter(|steps| !steps.is_empty())
    {
        out.push_str("\nSteps:\n");
        for step in steps {
            let seconds = step.duration_ms / 1000;
            let code = step
                .exit_code
                .filter(|code| *code != 0)
                .map(|code| format!(" (exit {code})"))
                .unwrap_or_default();
            out.push_str(&format!(
                "  {:<9} {}  {seconds}s{code}\n",
                step.status, step.name
            ));
        }
    }
    if let Some(line) = super::held_line(build) {
        out.push_str(&format!("\n{line}"));
    } else if build.status == "queued" {
        out.push_str(&format!(
            "\nRun `oore build why {}` to see what it waits for.\n",
            build.id
        ));
    }
    if super::is_failure(&build.status) {
        out.push_str(&format!(
            "\nRun `oore build why {}` to see why.\n",
            build.id
        ));
    }
    out
}

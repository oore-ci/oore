//! What is left to do, from an empty Oore to an app that reaches people.

use oore_contract::{ListBuildsResponse, ListRunnersResponse, ProjectDetailResponse};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::api::{OpError, Request};
use crate::app;
use crate::args::Id;
use crate::{Command, Cx, Effect, Meta, Op, name_operations};

#[derive(Debug, clap::Args, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct NextSteps {
    /// The app, by name or ID. Not needed when there is only one.
    #[arg(long, value_name = "APP")]
    pub app: Option<Id>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Step {
    /// What is true once it is done.
    pub what: &'static str,
    pub done: bool,
    /// How to do it, with commands or tools.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub how: Option<String>,
    /// Guides to read for it.
    #[serde(skip_serializing_if = "<[_]>::is_empty")]
    pub guides: &'static [&'static str],
}

#[derive(Debug, Serialize)]
pub struct Steps {
    pub app: Option<String>,
    pub steps: Vec<Step>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct StepsView {
    pub app: Option<String>,
    /// Those that are done.
    pub done: Vec<&'static str>,
    /// Those that are left, the next one first. Read their guides with
    /// read_guide.
    pub left: Vec<StepView>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct StepView {
    pub what: &'static str,
    pub how: Option<String>,
    pub guides: Vec<&'static str>,
}

fn step(what: &'static str, done: bool, how: &str, guides: &'static [&'static str]) -> Step {
    debug_assert!(
        guides
            .iter()
            .all(|guide| crate::guides::find(guide).is_some())
    );
    Step {
        what,
        done,
        how: (!done && !how.is_empty()).then(|| how.to_string()),
        guides: if done { &[] } else { guides },
    }
}

impl Op for NextSteps {
    const META: Meta = Meta {
        tool: "next_steps",
        command: Command::Is("next"),
        title: "What to do next",
        about: "Show what an app still needs, from its first build to testers and stores.",
        for_agents: "Start here when setting something up.",
        calls: &[
            "list_runners",
            "list_projects",
            "get_project",
            "list_builds",
        ],
        effect: Effect::Read,
        destructive: false,
        idempotent: true,
    };
    type Out = Steps;
    type View = StepsView;

    async fn run(&self, cx: &Cx<'_>) -> Result<Steps, OpError> {
        let runners: ListRunnersResponse = cx
            .api
            .read(Request::get(&["v1", "runners"], "runner list"))
            .await?;
        let is_online = runners.online_total > 0;
        let mut steps = vec![step(
            "A runner is online",
            is_online,
            match runners.runners.is_empty() {
                true => {
                    "On the machine that should build, run `oore install` on a Mac, or the command that Settings > Runners > Add runner shows."
                }
                false => "Every runner is offline. Run `oore status` on its machine.",
            },
            &[],
        )];

        let app = self.app(cx).await?;
        steps.push(step(
            "The app is in Oore",
            app.is_some(),
            "Add its repository.",
            &["add-app", "first-build"],
        ));
        let Some(app) = app else {
            return Ok(Steps { app: None, steps });
        };
        let detail: ProjectDetailResponse = cx
            .api
            .read(Request::get(&["v1", "projects", &app.id], "app lookup"))
            .await?;
        steps.push(step(
            "It has a pipeline",
            detail.pipeline_count > 0,
            "Run `oore init` in the repository, commit and push the file, then `oore app add` to read it.",
            &["pipeline-file"],
        ));

        let succeeded: ListBuildsResponse = cx
            .api
            .read(
                Request::get(&["v1", "builds"], "build list")
                    .query("project_id", &app.id)
                    .query("status", "succeeded")
                    .query("limit", 1),
            )
            .await?;
        // The newest build says what to do about it: wait, or see why.
        let newest = match (succeeded.total, detail.build_count) {
            (0, 1..) => cx
                .api
                .read::<ListBuildsResponse>(
                    Request::get(&["v1", "builds"], "build list")
                        .query("project_id", &app.id)
                        .query("limit", 1),
                )
                .await?
                .builds
                .pop()
                .map(|build| build.status),
            _ => None,
        };
        steps.push(step(
            "A build succeeded",
            succeeded.total > 0,
            match newest.as_deref() {
                None | Some("canceled" | "expired") => "Start one with `[run_build]`.",
                Some(status) if !crate::build::is_finished(status) => {
                    "One is on its way. Follow it with `[wait_for_build]`."
                }
                Some(_) => "See why the last one failed with `[diagnose_build]`.",
            },
            &["fix-a-build"],
        ));
        let setup = detail.setup;
        steps.push(step(
            "Release builds are signed",
            setup.release_signing,
            "Save the app's signing files and name them in the pipeline file.",
            &["signing-android", "signing-ios"],
        ));
        steps.push(step(
            "Builds reach testers",
            setup.testers || setup.store_publishing,
            "Send an install link, or add testers to the app.",
            &["testers", "people"],
        ));
        steps.push(step(
            "Builds go to a store",
            setup.store_publishing,
            "Connect the store, then add `publish` to the pipeline file.",
            &["store-google-play", "store-app-store"],
        ));
        Ok(Steps {
            app: Some(app.name),
            steps,
        })
    }

    fn view(&self, out: Steps) -> StepsView {
        let (done, left): (Vec<Step>, Vec<Step>) = out.steps.into_iter().partition(|s| s.done);
        StepsView {
            app: out.app,
            done: done.into_iter().map(|step| step.what).collect(),
            left: left
                .into_iter()
                .map(|step| StepView {
                    what: step.what,
                    how: step
                        .how
                        .map(|how| name_operations(&how, |meta| meta.tool.to_string())),
                    guides: step.guides.to_vec(),
                })
                .collect(),
        }
    }

    fn text(&self, out: &Steps) -> String {
        let mut text = out
            .app
            .as_ref()
            .map(|app| format!("{app}\n\n"))
            .unwrap_or_default();
        let next = out.steps.iter().position(|step| !step.done);
        for (index, step) in out.steps.iter().enumerate() {
            let mark = match step.done {
                true => "done",
                false if Some(index) == next => "next",
                false => "    ",
            };
            text.push_str(&format!("{mark}  {}\n", step.what));
            if Some(index) == next {
                if let Some(how) = &step.how {
                    let how = name_operations(how, |meta| {
                        meta.command
                            .shell()
                            .unwrap_or_else(|| meta.title.to_lowercase())
                    });
                    text.push_str(&format!("      {how}\n"));
                }
                for guide in step.guides {
                    text.push_str(&format!("      oore docs {guide}\n"));
                }
            }
        }
        if next.is_none() {
            text.push_str("\nEverything is set up.\n");
        }
        text
    }
}

impl NextSteps {
    /// The app that is named, that of the current repository, or the only
    /// one.
    async fn app(&self, cx: &Cx<'_>) -> Result<Option<oore_contract::Project>, OpError> {
        if let Some(app) = &self.app {
            return Ok(Some(app::resolve(cx.api, app.as_str()).await?));
        }
        if let Some(app) = app::here(cx).await? {
            return Ok(Some(app));
        }
        let mut apps = app::list(cx.api, None).await?;
        if apps.len() <= 1 {
            return Ok(apps.pop());
        }
        let names: String = apps.iter().map(|app| format!("\n  {}", app.name)).collect();
        Err(OpError::new(
            "app_required",
            format!("there are several apps, so specify which one:{names}"),
        )
        .with_hint("Pass one of them as the app, as listed."))
    }
}

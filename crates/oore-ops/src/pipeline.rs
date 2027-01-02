//! Pipelines: list them, find one by its name, and check what they need.

use std::collections::HashMap;

use oore_contract::{
    BuildPlatform, ListPipelinesResponse, Pipeline, PipelineDetailResponse, PipelineFileState,
    PipelineHealth, PipelineWorkflowSummary, PipelineWorkflowsResponse, ReadinessLevel,
    ReleaseStore, StoreReadinessResponse, ValidatePipelineResponse,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::api::{Api, OpError, Request};
use crate::app::{self, PAGE, pick_one, same_name};
use crate::args::Id;
use crate::text::{filled, render_table};
use crate::{Command, Cx, Effect, Failure, Meta, Op, exit};

#[derive(Debug, clap::Args, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ListPipelines {
    /// Only this app's pipelines. Takes a name or an ID.
    #[arg(long = "app", alias = "project", value_name = "APP")]
    pub app: Option<Id>,

    /// Only pipelines whose name contains this text.
    #[arg(long)]
    pub search: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct Pipelines {
    pub pipelines: Vec<Pipeline>,
    pub total: usize,
    /// App names by ID, as far as they are known.
    #[serde(skip)]
    pub apps: HashMap<String, String>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct PipelinesView {
    pub pipelines: Vec<PipelineView>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct PipelineView {
    pub id: String,
    pub name: String,
    pub project_id: String,
    pub app_name: Option<String>,
    pub workflow: Option<String>,
    pub config_path: String,
    pub enabled: bool,
    pub health: Option<PipelineHealth>,
}

impl Op for ListPipelines {
    const META: Meta = Meta {
        tool: "list_pipelines",
        command: Command::Is("pipeline list"),
        title: "List pipelines",
        about: "List pipelines, of one app or of every app.",
        for_agents: "health says whether the pipeline's .oore.yaml is usable.",
        calls: &[
            "list_pipelines",
            "list_all_pipelines",
            "get_project",
            "list_projects",
        ],
        effect: Effect::Read,
        destructive: false,
        idempotent: true,
    };
    type Out = Pipelines;
    type View = PipelinesView;

    async fn run(&self, cx: &Cx<'_>) -> Result<Pipelines, OpError> {
        let search = filled(self.search.as_deref());
        let (pipelines, apps) = match &self.app {
            Some(app) => {
                let app = app::resolve(cx.api, app.as_str()).await?;
                let pipelines = list_in(cx.api, &app.id, search).await?;
                (pipelines, HashMap::from([(app.id, app.name)]))
            }
            None => list_all(cx.api, search).await?,
        };
        Ok(Pipelines {
            total: pipelines.len(),
            pipelines,
            apps,
        })
    }

    fn view(&self, mut out: Pipelines) -> PipelinesView {
        PipelinesView {
            pipelines: std::mem::take(&mut out.pipelines)
                .into_iter()
                .map(|pipeline| PipelineView {
                    app_name: out.apps.get(&pipeline.project_id).cloned(),
                    id: pipeline.id,
                    name: pipeline.name,
                    project_id: pipeline.project_id,
                    workflow: pipeline.workflow,
                    config_path: pipeline.config_path,
                    enabled: pipeline.enabled,
                    health: pipeline.health,
                })
                .collect(),
        }
    }

    fn text(&self, out: &Pipelines) -> String {
        if out.pipelines.is_empty() {
            return "No pipelines.\n".into();
        }
        let rows: Vec<Vec<String>> = out
            .pipelines
            .iter()
            .map(|pipeline| {
                let app = out.apps.get(&pipeline.project_id);
                vec![
                    pipeline.id.clone(),
                    pipeline.name.clone(),
                    app.unwrap_or(&pipeline.project_id).clone(),
                    pipeline.workflow.clone().unwrap_or_default(),
                    if pipeline.enabled { "" } else { "disabled" }.to_string(),
                ]
            })
            .collect();
        render_table(&["ID", "PIPELINE", "APP", "WORKFLOW", ""], &rows)
    }
}

async fn list_in(
    api: &dyn Api,
    app_id: &str,
    search: Option<&str>,
) -> Result<Vec<Pipeline>, OpError> {
    let mut pipelines = Vec::new();
    loop {
        let request = Request::get(&["v1", "projects", app_id, "pipelines"], "pipeline listing")
            .query("limit", PAGE)
            .query("offset", pipelines.len())
            .maybe("search", search);
        let page: ListPipelinesResponse = api.read(request).await?;
        let done = page.pipelines.len() < PAGE
            || pipelines.len() + page.pipelines.len() >= usize::try_from(page.total).unwrap_or(0);
        pipelines.extend(page.pipelines);
        if done {
            return Ok(pipelines);
        }
    }
}

/// Every pipeline the caller can see, and the names of their apps. Uses
/// `GET /v1/pipelines` when the daemon has it.
async fn list_all(
    api: &dyn Api,
    search: Option<&str>,
) -> Result<(Vec<Pipeline>, HashMap<String, String>), OpError> {
    let page_from = |offset: usize| {
        Request::get(&["v1", "pipelines"], "pipeline listing")
            .query("limit", PAGE)
            .query("offset", offset)
            .maybe("search", search)
    };
    let mut page: Option<ListPipelinesResponse> = api.read_if_supported(page_from(0)).await?;
    if let Some(all) = &mut page {
        while all.pipelines.len() < usize::try_from(all.total).unwrap_or(0) {
            let next: ListPipelinesResponse = api.read(page_from(all.pipelines.len())).await?;
            if next.pipelines.is_empty() {
                break;
            }
            all.pipelines.extend(next.pipelines);
        }
    }
    let apps = match (&page, app::list(api, None).await) {
        // The names are only nice to have next to a full list.
        (Some(_), apps) => apps.unwrap_or_default(),
        (None, apps) => apps?,
    };
    let pipelines = match page {
        Some(page) => page.pipelines,
        None => {
            let mut all = Vec::new();
            for app in &apps {
                all.extend(list_in(api, &app.id, search).await?);
            }
            all
        }
    };
    let names = apps.into_iter().map(|app| (app.id, app.name)).collect();
    Ok((pipelines, names))
}

/// The pipeline with this ID, or else with this name, within `app` when one
/// is named.
pub async fn resolve(api: &dyn Api, value: &str, app: Option<&str>) -> Result<Pipeline, OpError> {
    let value = value.trim();
    let by_id = Request::get(&["v1", "pipelines", value], "pipeline lookup");
    if let Some(detail) = api
        .read_if_supported::<PipelineDetailResponse>(by_id)
        .await?
    {
        let pipeline = detail.pipeline;
        if let Some(app) = app
            && app != pipeline.project_id
            && app::resolve(api, app).await?.id != pipeline.project_id
        {
            return Err(
                OpError::not_found(format!("pipeline '{value}' belongs to another app"))
                    .with_hint("List the app's pipelines with [list_pipelines]."),
            );
        }
        return Ok(pipeline);
    }
    let found = named(api, value, app).await;
    match (&found, app, value.split_once('/')) {
        // `Kite/Android`, unless a pipeline is called that.
        (Err(error), None, Some((app, name))) if error.code == "not_found" => {
            named(api, name.trim(), Some(app.trim())).await
        }
        _ => found,
    }
}

/// The pipeline to use: the one that is named, or else the only one there is
/// to build in the app that is named, that the caller works in, or that is
/// the only app.
pub async fn choose(
    cx: &Cx<'_>,
    pipeline: Option<&Id>,
    app: Option<&Id>,
) -> Result<Pipeline, OpError> {
    if let Some(pipeline) = pipeline {
        return resolve(cx.api, pipeline.as_str(), app.map(Id::as_str)).await;
    }
    let app = match app {
        Some(app) => Some(app::resolve(cx.api, app.as_str()).await?),
        None => app::here(cx).await?,
    };
    let (mut pipelines, apps) = match app {
        Some(app) => {
            let pipelines = list_in(cx.api, &app.id, None).await?;
            (pipelines, HashMap::from([(app.id, app.name)]))
        }
        None => list_all(cx.api, None).await?,
    };
    pipelines.retain(|pipeline| pipeline.enabled);
    match pipelines.len() {
        0 => Err(OpError::not_found("there is no pipeline to use")
            .with_hint("[next_steps] shows what the app still needs. A pipeline that is turned off is only in [list_pipelines].")),
        1 => Ok(pipelines.remove(0)),
        count => {
            let listed: String = pipelines
                .iter()
                .take(20)
                .map(|pipeline| {
                    let app = apps.get(&pipeline.project_id);
                    let app = app.unwrap_or(&pipeline.project_id);
                    format!("\n  {app}/{}", pipeline.name)
                })
                .collect();
            Err(OpError::new(
                "pipeline_required",
                format!("name a pipeline, there are {count}:{listed}"),
            )
            .with_hint("Pass one of them as the pipeline, as listed."))
        }
    }
}

async fn named(api: &dyn Api, value: &str, app: Option<&str>) -> Result<Pipeline, OpError> {
    let (mut matches, apps) = match app {
        Some(app) => {
            let app = app::resolve(api, app).await?;
            let pipelines = list_in(api, &app.id, Some(value)).await?;
            (pipelines, HashMap::from([(app.id, app.name)]))
        }
        None => list_all(api, Some(value)).await?,
    };
    matches.retain(|pipeline| same_name(&pipeline.name, value));
    pick_one(
        "pipeline",
        value,
        matches,
        |pipeline| {
            let app = apps.get(&pipeline.project_id);
            format!(
                "{}/{}  {}",
                app.unwrap_or(&pipeline.project_id),
                pipeline.name,
                pipeline.id
            )
        },
        "[list_pipelines]",
        if app.is_none() {
            "Name the app too, as listed, or pass the pipeline's ID."
        } else {
            "Pass the pipeline's ID instead."
        },
    )
}

/// What finding a pipeline by its name may call.
macro_rules! calls_to_find_a_pipeline {
    ($($more:literal),*) => {
        &[
            "get_pipeline",
            "list_pipelines",
            "list_all_pipelines",
            "get_project",
            "list_projects",
            $($more),*
        ]
    };
}
pub(crate) use calls_to_find_a_pipeline;

#[derive(Debug, clap::Args, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ListWorkflows {
    /// Pipeline whose file to read, by name (Kite/Android) or ID. May be left
    /// out when the app has only one.
    pub pipeline: Option<Id>,

    /// App the pipeline belongs to, by name or ID, when its name is not
    /// unique.
    #[arg(long = "app", alias = "project", value_name = "APP")]
    pub app: Option<Id>,

    /// Branch, tag or commit to read the file at. Defaults to the project's
    /// default branch.
    #[arg(long = "ref", value_name = "REF")]
    #[serde(rename = "ref")]
    pub reference: Option<String>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct WorkflowsView {
    /// Whether the file is there and usable.
    pub state: PipelineFileState,
    #[serde(rename = "ref")]
    pub reference: Option<String>,
    pub path: Option<String>,
    pub errors: Vec<String>,
    pub default_workflow: Option<String>,
    pub workflows: Vec<WorkflowView>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct WorkflowView {
    pub name: String,
    pub platforms: Vec<BuildPlatform>,
    pub starts_on: String,
    pub publishes: Vec<String>,
    pub errors: Vec<String>,
}

impl Op for ListWorkflows {
    const META: Meta = Meta {
        tool: "list_workflows",
        command: Command::Is("pipeline workflows"),
        title: "List workflows",
        about: "List the workflows a build of a pipeline can name, read from its file.",
        for_agents: "",
        calls: calls_to_find_a_pipeline!["list_pipeline_workflows"],
        effect: Effect::Read,
        destructive: false,
        idempotent: true,
    };
    type Out = PipelineWorkflowsResponse;
    type View = WorkflowsView;

    async fn run(&self, cx: &Cx<'_>) -> Result<Self::Out, OpError> {
        let pipeline = choose(cx, self.pipeline.as_ref(), self.app.as_ref()).await?;
        let path = ["v1", "pipelines", &pipeline.id, "workflows"];
        let request =
            Request::get(&path, "workflow listing").maybe("ref", filled(self.reference.as_deref()));
        cx.api.read(request).await
    }

    fn view(&self, out: Self::Out) -> WorkflowsView {
        WorkflowsView {
            state: out.state,
            reference: out.reference,
            path: out.path,
            errors: out.errors,
            default_workflow: out.default_workflow,
            workflows: out
                .workflows
                .into_iter()
                .map(|workflow| WorkflowView {
                    starts_on: triggers_label(&workflow),
                    name: workflow.name,
                    platforms: workflow.platforms,
                    publishes: workflow.publishes,
                    errors: workflow.errors,
                })
                .collect(),
        }
    }

    fn text(&self, out: &Self::Out) -> String {
        render_workflows(out)
    }
}

fn triggers_label(workflow: &PipelineWorkflowSummary) -> String {
    if workflow.uses_pipeline_triggers {
        "pipeline trigger settings".to_string()
    } else if workflow.triggers.is_empty() {
        "manual only".to_string()
    } else {
        workflow.triggers.join("; ")
    }
}

/// The table `oore pipeline workflows` prints.
fn render_workflows(response: &PipelineWorkflowsResponse) -> String {
    let reference = response
        .reference
        .as_deref()
        .unwrap_or("the default branch");
    let path = response.path.as_deref().unwrap_or("the pipeline file");
    let mut out = String::new();
    match response.state {
        PipelineFileState::Missing => {
            out.push_str(&format!(
                "No pipeline file on {reference}; builds use the pipeline's settings.\n"
            ));
        }
        PipelineFileState::Invalid => {
            out.push_str(&format!("{path} on {reference} has errors:\n"));
            for error in &response.errors {
                out.push_str(&format!("  {error}\n"));
            }
        }
        PipelineFileState::Unavailable => {
            out.push_str(&format!(
                "Could not read the pipeline file on {reference}:\n"
            ));
            for error in &response.errors {
                out.push_str(&format!("  {error}\n"));
            }
        }
        PipelineFileState::Valid if response.workflows.is_empty() => {
            out.push_str(&format!(
                "{path} on {reference} has no named workflows; builds run the whole file.\n"
            ));
        }
        PipelineFileState::Valid => {
            out.push_str(&format!("{path} on {reference}\n\n"));
            let rows: Vec<Vec<String>> = response
                .workflows
                .iter()
                .map(|workflow| {
                    let mut name = workflow.name.clone();
                    if response.default_workflow.as_deref() == Some(workflow.name.as_str()) {
                        name.push_str(" (default)");
                    }
                    let platforms = workflow
                        .platforms
                        .iter()
                        .map(|platform| platform.as_str())
                        .collect::<Vec<_>>()
                        .join(", ");
                    vec![name, platforms, triggers_label(workflow)]
                })
                .collect();
            let header = ["WORKFLOW", "PLATFORMS", "STARTS ON"];
            out.push_str(&render_table(&header, &rows));
            for workflow in &response.workflows {
                for publish in &workflow.publishes {
                    out.push_str(&format!("\n{}: {publish}", workflow.name));
                }
                for error in &workflow.errors {
                    out.push_str(&format!("\n{}: error: {error}", workflow.name));
                }
            }
            if response
                .workflows
                .iter()
                .any(|workflow| !workflow.publishes.is_empty() || !workflow.errors.is_empty())
            {
                out.push('\n');
            }
            if response.default_workflow.is_none() && response.workflows.len() > 1 {
                out.push_str(
                    "\nNo default workflow: name one with `oore build run --workflow`; \
                     triggers start every workflow that matches.\n",
                );
            }
        }
    }
    if let Some(default) = response.default_workflow.as_deref()
        && response.state == PipelineFileState::Valid
        && !response
            .workflows
            .iter()
            .any(|workflow| workflow.name == default)
    {
        out.push_str(&format!(
            "\nThe default workflow {default} is not in {path} on {reference}.\n"
        ));
    }
    out
}

#[derive(Debug, clap::Args, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CheckPipelineFile {
    /// The whole .oore.yaml file.
    pub yaml: String,

    /// Check this workflow of the file.
    #[arg(long)]
    pub workflow: Option<String>,
}

impl Op for CheckPipelineFile {
    const META: Meta = Meta {
        tool: "validate_pipeline_file",
        command: Command::None("`oore pipeline validate` checks the file itself, without a server"),
        title: "Check a pipeline file",
        about: "Check the text of an .oore.yaml file and list its errors. Saves nothing.",
        for_agents: "",
        calls: &["validate_pipeline"],
        effect: Effect::Read,
        destructive: false,
        idempotent: true,
    };
    type Out = ValidatePipelineResponse;
    type View = ValidatePipelineResponse;

    async fn run(&self, cx: &Cx<'_>) -> Result<Self::Out, OpError> {
        #[derive(Serialize)]
        struct Body<'a> {
            repository_yaml: &'a str,
            #[serde(skip_serializing_if = "Option::is_none")]
            workflow: Option<&'a str>,
        }
        let request = Request::post(&["v1", "pipelines", "validate"], "file check").body(&Body {
            repository_yaml: &self.yaml,
            workflow: filled(self.workflow.as_deref()),
        });
        cx.api.read(request).await
    }

    fn view(&self, out: Self::Out) -> ValidatePipelineResponse {
        out
    }

    fn text(&self, out: &Self::Out) -> String {
        match out.valid {
            true => "The file is valid.\n".into(),
            false => out
                .errors
                .iter()
                .map(|error| format!("{error}\n"))
                .collect(),
        }
    }
}

#[derive(Debug, clap::Args, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CheckStoreReadiness {
    /// Pipeline whose next store upload to check, by name (Kite/Android) or
    /// ID. May be left out when the app has only one.
    pub pipeline: Option<Id>,

    /// App the pipeline belongs to, by name or ID, when its name is not
    /// unique.
    #[arg(long = "app", alias = "project", value_name = "APP")]
    pub app: Option<Id>,
}

impl Op for CheckStoreReadiness {
    const META: Meta = Meta {
        tool: "get_store_readiness",
        command: Command::Is("pipeline readiness"),
        title: "Check store readiness",
        about: "Check what would stop the pipeline's next store upload.",
        for_agents: "Items with level block stop it.",
        calls: calls_to_find_a_pipeline!["get_pipeline_publish_readiness"],
        effect: Effect::Read,
        destructive: false,
        idempotent: true,
    };
    type Out = StoreReadinessResponse;
    type View = StoreReadinessResponse;

    async fn run(&self, cx: &Cx<'_>) -> Result<Self::Out, OpError> {
        let pipeline = choose(cx, self.pipeline.as_ref(), self.app.as_ref()).await?;
        let path = ["v1", "pipelines", &pipeline.id, "publish", "readiness"];
        cx.api.read(Request::get(&path, "readiness check")).await
    }

    fn view(&self, out: Self::Out) -> StoreReadinessResponse {
        out
    }

    fn text(&self, out: &Self::Out) -> String {
        render_readiness(out)
    }

    /// Scripts can stop before a long build when something blocks the
    /// upload.
    fn failure(&self, out: &Self::Out) -> Option<Failure> {
        let blocked =
            |item: &oore_contract::StoreReadinessItem| item.level == ReadinessLevel::Block;
        out.items.iter().any(blocked).then(|| Failure {
            exit: exit::BLOCKED,
            code: "readiness_blocked",
            message: "something blocks the next store upload".into(),
        })
    }
}

/// The checklist for a person, problems first.
fn render_readiness(response: &StoreReadinessResponse) -> String {
    if response.items.is_empty() {
        return "Nothing to check: this pipeline has no store uploads turned on.\n".to_string();
    }
    let mut items: Vec<_> = response.items.iter().collect();
    items.sort_by_key(|item| std::cmp::Reverse(item.level));
    let problems = items
        .iter()
        .filter(|item| item.level != ReadinessLevel::Ok)
        .count();
    let mut out = if problems == 0 {
        "Ready to submit.\n\n".to_string()
    } else {
        format!(
            "{problems} {} before the next store upload.\n\n",
            if problems == 1 {
                "thing to fix"
            } else {
                "things to fix"
            }
        )
    };
    for item in items {
        let mark = match item.level {
            ReadinessLevel::Block => "✗",
            ReadinessLevel::Warn => "!",
            ReadinessLevel::Ok => "✓",
        };
        let store = match item.store {
            ReleaseStore::GooglePlay => "Google Play",
            ReleaseStore::AppStore => "App Store",
        };
        let remembered = if item.remembered {
            " (from the store's last refusal)"
        } else {
            ""
        };
        out.push_str(&format!("{mark} {store}: {}{remembered}\n", item.title));
        if let Some(detail) = item
            .detail
            .as_deref()
            .filter(|_| item.level != ReadinessLevel::Ok)
        {
            out.push_str(&format!("    {detail}\n"));
        }
        if let Some(url) = item
            .console_url
            .as_deref()
            .filter(|_| item.level != ReadinessLevel::Ok)
        {
            out.push_str(&format!("    Fix it: {url}\n"));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn readiness_lists_problems_first() {
        use oore_contract::{PublishPreflight, StoreReadinessItem};
        let item = |code: &str, level, title: &str| StoreReadinessItem {
            store: ReleaseStore::AppStore,
            code: code.into(),
            level,
            title: title.into(),
            detail: Some("Answer them in App Store Connect.".into()),
            console_url: Some("https://appstoreconnect.apple.com/apps/1".into()),
            remembered: false,
        };
        let response = StoreReadinessResponse {
            pipeline_id: "pl1".into(),
            items: vec![
                item("api_key", ReadinessLevel::Ok, "API key works"),
                item(
                    "age_rating",
                    ReadinessLevel::Block,
                    "Age rating questions are unanswered",
                ),
            ],
            preflight: PublishPreflight::Auto,
            checked_at: 0,
        };
        let text = render_readiness(&response);
        assert!(text.starts_with("1 thing to fix"));
        let blocking = text.find("✗ App Store: Age rating").unwrap();
        let ok = text.find("✓ App Store: API key works").unwrap();
        assert!(blocking < ok);
        assert!(text.contains("Fix it: https://appstoreconnect.apple.com/apps/1"));
    }

    fn summary(name: &str, platforms: Vec<BuildPlatform>) -> PipelineWorkflowSummary {
        PipelineWorkflowSummary {
            name: name.to_string(),
            platforms,
            triggers: Vec::new(),
            uses_pipeline_triggers: true,
            publishes: Vec::new(),
            signing: Default::default(),
            errors: Vec::new(),
        }
    }

    fn listing(state: PipelineFileState) -> PipelineWorkflowsResponse {
        PipelineWorkflowsResponse {
            pipeline_id: "pipe-1".to_string(),
            reference: Some("main".to_string()),
            state,
            path: Some(".oore.yaml".to_string()),
            errors: Vec::new(),
            default_workflow: None,
            workflows: Vec::new(),
        }
    }

    #[test]
    fn workflows_print_as_a_table_with_the_default_marked() {
        let mut response = listing(PipelineFileState::Valid);
        let mut release = summary("release", vec![BuildPlatform::Android, BuildPlatform::Ios]);
        release.uses_pipeline_triggers = false;
        release.triggers = vec!["push to main".to_string(), "tag v*".to_string()];
        release.publishes =
            vec!["ios publishes to the TestFlight group QA (.oore.yaml)".to_string()];
        response.workflows = vec![summary("adhoc", vec![BuildPlatform::Android]), release];
        response.default_workflow = Some("release".to_string());

        let text = render_workflows(&response);
        assert_eq!(
            text,
            ".oore.yaml on main\n\n\
             WORKFLOW           PLATFORMS     STARTS ON\n\
             adhoc              android       pipeline trigger settings\n\
             release (default)  android, ios  push to main; tag v*\n\
             \nrelease: ios publishes to the TestFlight group QA (.oore.yaml)\n"
        );

        response.default_workflow = None;
        assert!(render_workflows(&response).contains("No default workflow"));
    }

    #[test]
    fn workflows_say_why_there_is_nothing_to_pick() {
        assert_eq!(
            render_workflows(&listing(PipelineFileState::Missing)),
            "No pipeline file on main; builds use the pipeline's settings.\n"
        );
        let mut invalid = listing(PipelineFileState::Invalid);
        invalid.errors = vec!["workflows.release: unknown key".to_string()];
        assert_eq!(
            render_workflows(&invalid),
            ".oore.yaml on main has errors:\n  workflows.release: unknown key\n"
        );
        let mut stale = listing(PipelineFileState::Valid);
        stale.workflows = vec![summary("adhoc", vec![BuildPlatform::Android])];
        stale.default_workflow = Some("release".to_string());
        assert!(
            render_workflows(&stale)
                .ends_with("The default workflow release is not in .oore.yaml on main.\n")
        );
    }
}

//! `oore app|pipeline|runner update` and `delete`: change or remove what is
//! set up already. They are for people, so agents have no tool for them.

use clap::Args;
use oore_contract::{
    ListRunnersResponse, ProjectDetailResponse, Runner, UpdatePipelineRequest,
    UpdateProjectRequest, UpdateRunnerRequest,
};
use reqwest::Method;
use serde_json::json;

use crate::admin_api::{api_url, call, confirm, decode, get, get_all, print_json};
use crate::build_commands::{Api, ApiConnectionArgs};
use crate::cli_contract::{CliError, check_usage};
use crate::ops::into_cli;

#[derive(Debug, Args)]
struct DeleteOptions {
    /// Delete without asking. Required when no terminal is attached.
    #[arg(long, short = 'y')]
    yes: bool,

    #[command(flatten)]
    connection: ApiConnectionArgs,

    /// Print `{"deleted": true, "id": "..."}` as JSON.
    #[arg(long)]
    json: bool,
}

#[derive(Debug, Args)]
struct UpdateOptions {
    #[command(flatten)]
    connection: ApiConnectionArgs,

    /// Print the daemon's response as JSON.
    #[arg(long)]
    json: bool,
}

#[derive(Debug, Args)]
#[command(group = clap::ArgGroup::new("change").required(true).multiple(true))]
pub(crate) struct AppUpdateArgs {
    /// The app, by name, repository or ID.
    app: String,

    /// New name.
    #[arg(long, group = "change")]
    name: Option<String>,

    /// What the app is, in a line.
    #[arg(long, group = "change")]
    description: Option<String>,

    /// The branch Oore reads the pipeline files from.
    #[arg(long, value_name = "BRANCH", group = "change")]
    default_branch: Option<String>,

    /// Whether a new Oore file in the repository becomes a pipeline by
    /// itself.
    #[arg(long, value_name = "BOOL", group = "change")]
    auto_add_pipelines: Option<bool>,

    #[command(flatten)]
    options: UpdateOptions,
}

#[derive(Debug, Args)]
pub(crate) struct AppDeleteArgs {
    /// The app, by name, repository or ID.
    app: String,

    #[command(flatten)]
    options: DeleteOptions,
}

#[derive(Debug, Args)]
#[command(group = clap::ArgGroup::new("change").required(true).multiple(true))]
pub(crate) struct PipelineUpdateArgs {
    /// The pipeline: its ID, its name, or App/Pipeline.
    pipeline: String,

    /// The app the pipeline belongs to, by name or ID.
    #[arg(long)]
    app: Option<String>,

    /// New name.
    #[arg(long, group = "change")]
    name: Option<String>,

    /// The Oore file in the repository it builds from.
    #[arg(long, value_name = "PATH", group = "change")]
    config_file: Option<String>,

    /// Stop a build after this many minutes.
    #[arg(long, value_name = "MINUTES", group = "change")]
    timeout: Option<u32>,

    /// Let pushes and schedules start it again.
    #[arg(long, group = "change")]
    enable: bool,

    /// Turn it off: pushes and schedules no longer start it. A person still
    /// can.
    #[arg(long, group = "change", conflicts_with = "enable")]
    disable: bool,

    #[command(flatten)]
    options: UpdateOptions,
}

#[derive(Debug, Args)]
pub(crate) struct PipelineDeleteArgs {
    /// The pipeline: its ID, its name, or App/Pipeline.
    pipeline: String,

    /// The app the pipeline belongs to, by name or ID.
    #[arg(long)]
    app: Option<String>,

    #[command(flatten)]
    options: DeleteOptions,
}

#[derive(Debug, Args)]
#[command(group = clap::ArgGroup::new("change").required(true).multiple(true))]
pub(crate) struct RunnerUpdateArgs {
    /// The runner, by name or ID.
    runner: String,

    /// New name.
    #[arg(long, group = "change")]
    name: Option<String>,

    /// Replace its own labels, separated by commas. An empty value removes
    /// them. The labels Oore detects stay.
    #[arg(
        long,
        value_name = "LABELS",
        group = "change",
        allow_hyphen_values = true
    )]
    labels: Option<String>,

    /// How many builds it runs at the same time, from 1 to 8.
    #[arg(long, value_name = "COUNT", group = "change")]
    max_builds: Option<u32>,

    #[command(flatten)]
    options: UpdateOptions,
}

#[derive(Debug, Args)]
pub(crate) struct RunnerDeleteArgs {
    /// The runner, by name or ID.
    runner: String,

    #[command(flatten)]
    options: DeleteOptions,
}

/// A name or path as typed, refused when nothing is left of it.
fn filled(value: Option<String>, flag: &str) -> anyhow::Result<Option<String>> {
    let Some(value) = value else { return Ok(None) };
    let value = value.trim();
    check_usage(!value.is_empty(), format!("{flag} must not be empty"))?;
    Ok(Some(value.to_string()))
}

async fn save(
    api: &Api,
    method: Method,
    path: &[&str],
    change: &impl serde::Serialize,
    json: bool,
    what: &str,
    saved: &str,
) -> anyhow::Result<()> {
    let body = serde_json::to_value(change)?;
    let answer = call(api, method, api_url(api, path)?, Some(&body), what).await?;
    if json {
        return print_json(&answer);
    }
    println!("{saved}");
    // A pipeline whose file is missing or broken still saves.
    let health = &answer["pipeline"]["health"];
    if health["state"] != "ok"
        && let Some(message) = health["message"].as_str()
    {
        println!("{message}");
    }
    Ok(())
}

async fn delete(
    api: &Api,
    path: &[&str],
    options: &DeleteOptions,
    question: &str,
    what: &str,
    deleted: &str,
) -> anyhow::Result<()> {
    confirm(options.yes, question)?;
    call(api, Method::DELETE, api_url(api, path)?, None, what).await?;
    if options.json {
        return print_json(&json!({ "deleted": true, "id": path.last() }));
    }
    println!("{deleted}");
    Ok(())
}

pub(crate) async fn update_app(args: AppUpdateArgs) -> anyhow::Result<()> {
    let change = UpdateProjectRequest {
        name: filled(args.name, "--name")?,
        description: args.description,
        repository_id: None,
        default_branch: filled(args.default_branch, "--default-branch")?,
        settings: None,
        auto_add_pipelines: args.auto_add_pipelines,
    };
    let api = Api::connect(&args.options.connection)?;
    let app = oore_ops::app::resolve(&api, &args.app)
        .await
        .map_err(into_cli)?;
    let saved = format!("Saved {}.", change.name.as_deref().unwrap_or(&app.name));
    let path = ["projects", &app.id];
    let json = args.options.json;
    save(
        &api,
        Method::PATCH,
        &path,
        &change,
        json,
        "app update",
        &saved,
    )
    .await
}

pub(crate) async fn delete_app(args: AppDeleteArgs) -> anyhow::Result<()> {
    let api = Api::connect(&args.options.connection)?;
    let app = oore_ops::app::resolve(&api, &args.app)
        .await
        .map_err(into_cli)?;
    let what = "app lookup";
    let detail = get(&api, api_url(&api, &["projects", &app.id])?, what).await?;
    let detail: ProjectDetailResponse = decode(&detail, what)?;
    let question = format!(
        "Delete {} with its pipelines ({}), its builds ({}), their files and its releases? This cannot be undone.",
        app.name, detail.pipeline_count, detail.build_count
    );
    let deleted = format!("Deleted {}.", app.name);
    let path = ["projects", &app.id];
    delete(
        &api,
        &path,
        &args.options,
        &question,
        "app delete",
        &deleted,
    )
    .await
}

pub(crate) async fn update_pipeline(args: PipelineUpdateArgs) -> anyhow::Result<()> {
    let change = UpdatePipelineRequest {
        name: filled(args.name, "--name")?,
        config_path: filled(args.config_file, "--config-file")?,
        timeout_minutes: args.timeout,
        enabled: (args.enable || args.disable).then_some(args.enable),
        ..UpdatePipelineRequest::default()
    };
    let api = Api::connect(&args.options.connection)?;
    let pipeline = oore_ops::pipeline::resolve(&api, &args.pipeline, args.app.as_deref())
        .await
        .map_err(into_cli)?;
    let name = change.name.as_deref().unwrap_or(&pipeline.name);
    let saved = match change.enabled {
        Some(true) => format!("Saved {name}. Pushes and schedules start it again."),
        Some(false) => format!("Saved {name}. Pushes and schedules no longer start it."),
        None => format!("Saved {name}."),
    };
    let path = ["pipelines", &pipeline.id];
    let json = args.options.json;
    save(
        &api,
        Method::PATCH,
        &path,
        &change,
        json,
        "pipeline update",
        &saved,
    )
    .await
}

pub(crate) async fn delete_pipeline(args: PipelineDeleteArgs) -> anyhow::Result<()> {
    let api = Api::connect(&args.options.connection)?;
    let pipeline = oore_ops::pipeline::resolve(&api, &args.pipeline, args.app.as_deref())
        .await
        .map_err(into_cli)?;
    let app = oore_ops::app::resolve(&api, &pipeline.project_id)
        .await
        .map_err(into_cli)?;
    let name = format!("{}/{}", app.name, pipeline.name);
    let question = format!(
        "Delete {name} with its builds, their files, its secrets and its settings? This cannot be undone."
    );
    let deleted = format!("Deleted {name}.");
    let path = ["pipelines", &pipeline.id];
    delete(
        &api,
        &path,
        &args.options,
        &question,
        "pipeline delete",
        &deleted,
    )
    .await
}

async fn find_runner(api: &Api, value: &str) -> anyhow::Result<Runner> {
    let what = "runner list";
    let listed = get_all(api, api_url(api, &["runners"])?, "runners", what).await?;
    let runners = decode::<ListRunnersResponse>(&listed, what)?.runners;
    let value = value.trim();
    let by_id = runners.iter().find(|runner| runner.id == value).cloned();
    if let Some(runner) = by_id {
        return Ok(runner);
    }
    let named = runners
        .into_iter()
        .filter(|runner| runner.name.trim().eq_ignore_ascii_case(value))
        .collect();
    oore_ops::app::pick_one(
        "runner",
        value,
        named,
        |runner| format!("{}  {}", runner.id, runner.name),
        "`oore runner list`",
        "Pass the runner's ID instead.",
    )
    .map_err(into_cli)
}

pub(crate) async fn update_runner(args: RunnerUpdateArgs) -> anyhow::Result<()> {
    let change = UpdateRunnerRequest {
        name: filled(args.name, "--name")?,
        custom_labels: args.labels.map(|labels| {
            labels
                .split(',')
                .map(|label| label.trim().to_lowercase())
                .filter(|label| !label.is_empty())
                .collect()
        }),
        max_concurrent_builds: args.max_builds,
    };
    let api = Api::connect(&args.options.connection)?;
    let runner = find_runner(&api, &args.runner).await?;
    let saved = format!("Saved {}.", change.name.as_deref().unwrap_or(&runner.name));
    let path = ["runners", &runner.id];
    let json = args.options.json;
    save(
        &api,
        Method::PATCH,
        &path,
        &change,
        json,
        "runner update",
        &saved,
    )
    .await
}

pub(crate) async fn delete_runner(args: RunnerDeleteArgs) -> anyhow::Result<()> {
    let api = Api::connect(&args.options.connection)?;
    let runner = find_runner(&api, &args.runner).await?;
    let question = format!(
        "Remove runner {}? It can no longer connect or build until it joins again.",
        runner.name
    );
    confirm(args.options.yes, &question)?;
    let url = api_url(&api, &["runners", &runner.id])?;
    let result = call(&api, Method::DELETE, url, None, "runner delete").await;
    // The daemon keeps the row of a runner that built something, but ends its
    // access, which is what was asked.
    let is_kept = match result {
        Ok(_) => false,
        Err(error) => match error.downcast_ref::<CliError>() {
            Some(refused) if refused.code == "runner_has_builds" => true,
            _ => return Err(error),
        },
    };
    if args.options.json {
        return print_json(&json!({ "deleted": !is_kept, "revoked": true, "id": runner.id }));
    }
    match is_kept {
        true => println!(
            "{} can no longer connect. It stays in the list because builds ran on it.",
            runner.name
        ),
        false => println!("Removed runner {}.", runner.name),
    }
    Ok(())
}

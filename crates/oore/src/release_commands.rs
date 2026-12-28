//! `oore release ...`: the operations of `oore-ops` on store releases, and
//! release freezes. Every write takes `--dry-run`, asks first in a terminal
//! and needs `--yes` without one, and names the token ability it needs when
//! the daemon refuses it.

use clap::{Args, Subcommand};
use oore_contract::ListReleaseFreezesResponse;
use oore_ops::Op as _;
use oore_ops::release::{
    ApproveRelease, CompleteRelease, HaltRelease, ListReleases, PauseRelease, RaiseRelease,
    ReleaseNow, ResumeRelease, RetryRelease, ShowRelease,
};
use serde_json::{Value, json};

use crate::admin_api::{
    self, api_url, call, confirm, decode, format_time, get, print_json, with_forbidden_hint,
};
use crate::build_commands::{Api, ApiConnectionArgs};
use crate::cli_contract::CliError;
use crate::ops::{self, ActArgs, OpArgs};

pub(crate) const OPERATE_HINT: &str = "This needs the release_operate ability (pause, halt and retry). Ask an admin for a token that has it.";
pub(crate) const MANAGE_HINT: &str = "This needs the release_manage ability (raise, resume, complete, approve, release now and promote). Ask an admin for a token that has it.";

#[derive(Debug, Args)]
pub(crate) struct ReleaseArgs {
    #[command(subcommand)]
    pub(crate) command: ReleaseSubcommand,
}

#[derive(Debug, Subcommand)]
pub(crate) enum ReleaseSubcommand {
    #[command(about = ListReleases::META.about)]
    List(OpArgs<ListReleases>),
    #[command(about = ShowRelease::META.about)]
    Show(OpArgs<ShowRelease>),
    #[command(about = PauseRelease::META.about)]
    Pause(ActArgs<PauseRelease>),
    #[command(about = HaltRelease::META.about)]
    Halt(ActArgs<HaltRelease>),
    #[command(about = ResumeRelease::META.about)]
    Resume(ActArgs<ResumeRelease>),
    #[command(about = CompleteRelease::META.about)]
    Complete(ActArgs<CompleteRelease>),
    #[command(about = ApproveRelease::META.about)]
    Approve(ActArgs<ApproveRelease>),
    #[command(about = ReleaseNow::META.about)]
    ReleaseNow(ActArgs<ReleaseNow>),
    #[command(about = RetryRelease::META.about)]
    Retry(ActArgs<RetryRelease>),
    #[command(about = RaiseRelease::META.about)]
    Raise(ActArgs<RaiseRelease>),
    /// List, set and clear release freezes, which stop new store releases.
    Freeze(FreezeArgs),
}

/// What setting and lifting a freeze takes.
#[derive(Debug, Args)]
pub(crate) struct WriteArgs {
    /// Print what would be sent, and change nothing.
    #[arg(long, default_value = "false")]
    dry_run: bool,

    /// Go ahead without asking. Required when no terminal is attached.
    #[arg(long, short = 'y', default_value = "false")]
    yes: bool,

    /// When the token must ask a person first, wait for their answer
    /// instead of exiting 2.
    #[arg(long, default_value = "false")]
    wait: bool,

    #[command(flatten)]
    connection: ApiConnectionArgs,

    /// Print the result as JSON.
    #[arg(long, default_value = "false")]
    json: bool,
}

#[derive(Debug, Args)]
pub(crate) struct FreezeArgs {
    #[command(subcommand)]
    command: FreezeSubcommand,
}

#[derive(Debug, Subcommand)]
enum FreezeSubcommand {
    /// List the freezes in force.
    List(FreezeListArgs),
    /// Freeze store releases for one app, or for every app without
    /// --app. Needs release_manage.
    Set(FreezeSetArgs),
    /// Lift a freeze. Needs release_manage.
    Clear(FreezeClearArgs),
}

#[derive(Debug, Args)]
struct FreezeListArgs {
    #[command(flatten)]
    connection: ApiConnectionArgs,

    /// Print the daemon's response as JSON.
    #[arg(long, default_value = "false")]
    json: bool,
}

#[derive(Debug, Args)]
struct FreezeSetArgs {
    /// Freeze only this app.
    #[arg(long = "app", alias = "project", value_name = "APP")]
    app: Option<String>,

    /// Why, recorded with the freeze.
    #[arg(long)]
    reason: Option<String>,

    #[command(flatten)]
    write: WriteArgs,
}

#[derive(Debug, Args)]
struct FreezeClearArgs {
    /// Freeze ID, from `oore release freeze list`.
    freeze_id: String,

    #[command(flatten)]
    write: WriteArgs,
}

pub(crate) async fn handle(args: ReleaseArgs) -> anyhow::Result<()> {
    match args.command {
        ReleaseSubcommand::List(args) => ops::run(args).await,
        ReleaseSubcommand::Show(args) => ops::run(args).await,
        ReleaseSubcommand::Pause(args) => ops::act(args).await,
        ReleaseSubcommand::Halt(args) => ops::act(args).await,
        ReleaseSubcommand::Resume(args) => ops::act(args).await,
        ReleaseSubcommand::Complete(args) => ops::act(args).await,
        ReleaseSubcommand::Approve(args) => ops::act(args).await,
        ReleaseSubcommand::ReleaseNow(args) => ops::act(args).await,
        ReleaseSubcommand::Retry(args) => ops::act(args).await,
        ReleaseSubcommand::Raise(args) => ops::act(args).await,
        ReleaseSubcommand::Freeze(args) => match args.command {
            FreezeSubcommand::List(args) => list_freezes(args).await,
            FreezeSubcommand::Set(args) => set_freeze(args).await,
            FreezeSubcommand::Clear(args) => clear_freeze(args).await,
        },
    }
}

/// What `--dry-run` prints.
pub(crate) fn dry_run_plan(method: &str, path: &str, body: &Value, extra: Value) -> Value {
    let mut plan = json!({ "dry_run": true, "method": method, "path": path, "body": body });
    if let (Some(plan), Value::Object(extra)) = (plan.as_object_mut(), extra) {
        plan.extend(extra);
    }
    plan
}

pub(crate) fn print_plan(plan: &Value, json_output: bool) -> anyhow::Result<()> {
    if json_output {
        return print_json(plan);
    }
    println!(
        "Would send {} {} {}",
        plan["method"].as_str().unwrap_or(""),
        plan["path"].as_str().unwrap_or(""),
        plan["body"]
    );
    if let Some(actions) = plan["allowed_actions"].as_array() {
        let actions = actions.iter().filter_map(Value::as_str).collect::<Vec<_>>();
        println!(
            "The release allows now: {}",
            if actions.is_empty() {
                "nothing".to_string()
            } else {
                actions.join(", ")
            }
        );
    }
    if plan["allowed"] == json!(false) {
        println!("This action is not allowed in the release's current state.");
    }
    println!("Nothing was changed.");
    Ok(())
}

async fn list_freezes(args: FreezeListArgs) -> anyhow::Result<()> {
    let api = Api::connect(&args.connection)?;
    let response = get(&api, api_url(&api, &["release-freezes"])?, "freeze list").await?;
    if args.json {
        return print_json(&response);
    }
    let list: ListReleaseFreezesResponse = decode(&response, "freeze list")?;
    if list.freezes.is_empty() {
        println!("No release freezes.");
        return Ok(());
    }
    let rows = list
        .freezes
        .iter()
        .map(|freeze| {
            vec![
                freeze.id.clone(),
                freeze
                    .project_name
                    .clone()
                    .or_else(|| freeze.project_id.clone())
                    .unwrap_or_else(|| "every app".into()),
                freeze.reason.clone(),
                format_time(Some(freeze.created_at)),
                freeze.created_by_email.clone().unwrap_or_default(),
            ]
        })
        .collect::<Vec<_>>();
    admin_api::print_table(&["ID", "APP", "REASON", "SINCE", "BY"], &rows);
    Ok(())
}

async fn set_freeze(args: FreezeSetArgs) -> anyhow::Result<()> {
    let reason = args
        .reason
        .as_deref()
        .map(str::trim)
        .filter(|reason| !reason.is_empty())
        .ok_or_else(|| CliError::usage("--reason is required to set a freeze"))?;
    let api = Api::connect(&args.write.connection)?;
    let mut body = json!({ "reason": reason });
    if let Some(app) = &args.app {
        body["project_id"] = json!(ops::app_id(&api, app).await?);
    }
    if args.write.dry_run {
        return print_plan(
            &dry_run_plan("PUT", "/v1/release-freezes", &body, json!({})),
            args.write.json,
        );
    }
    let scope = args
        .app
        .as_deref()
        .map(|app| format!("app {app}"))
        .unwrap_or_else(|| "every app".to_string());
    confirm(
        args.write.yes,
        &format!("Freeze store releases for {scope}?"),
    )?;
    crate::approval_wait::wait_for_approval(args.write.wait);
    let saved = call(
        &api,
        reqwest::Method::PUT,
        api_url(&api, &["release-freezes"])?,
        Some(&body),
        "freeze set",
    )
    .await
    .map_err(|error| with_forbidden_hint(error, MANAGE_HINT))?;
    if args.write.json {
        return print_json(&saved);
    }
    println!(
        "Froze store releases for {scope} ({}).",
        saved["id"].as_str().unwrap_or("")
    );
    Ok(())
}

async fn clear_freeze(args: FreezeClearArgs) -> anyhow::Result<()> {
    let id = args.freeze_id.trim();
    if args.write.dry_run {
        return print_plan(
            &dry_run_plan(
                "DELETE",
                &format!("/v1/release-freezes/{id}"),
                &Value::Null,
                json!({}),
            ),
            args.write.json,
        );
    }
    confirm(args.write.yes, &format!("Lift release freeze {id}?"))?;
    crate::approval_wait::wait_for_approval(args.write.wait);
    let api = Api::connect(&args.write.connection)?;
    call(
        &api,
        reqwest::Method::DELETE,
        api_url(&api, &["release-freezes", id])?,
        None,
        "freeze clear",
    )
    .await
    .map_err(|error| with_forbidden_hint(error, MANAGE_HINT))?;
    if args.write.json {
        return print_json(&json!({ "cleared": true, "id": id }));
    }
    println!("Lifted release freeze {id}.");
    Ok(())
}

//! `oore tester group list|create|update|delete` and `oore runner list`: who
//! gets builds to test, and which runners can take builds.

use clap::{Args, Subcommand};
use oore_contract::{ListRunnersResponse, User};
use oore_ops::Op as _;
use oore_ops::tester::{self, ListTesterGroups};
use serde_json::{Value, json};

use crate::admin_api::{self, api_url, call, confirm, decode, format_time, get, print_json};
use crate::build_commands::{Api, ApiConnectionArgs};
use crate::cli_contract::check_usage;
use crate::ops::{self, OpArgs, into_cli};

#[derive(Debug, Args)]
pub(crate) struct TesterArgs {
    #[command(subcommand)]
    pub(crate) command: TesterSubcommand,
}

#[derive(Debug, Subcommand)]
pub(crate) enum TesterSubcommand {
    /// Manage tester groups: named lists of people who get builds to test.
    Group(TesterGroupArgs),
}

#[derive(Debug, Args)]
pub(crate) struct TesterGroupArgs {
    #[command(subcommand)]
    command: TesterGroupSubcommand,
}

#[derive(Debug, Subcommand)]
enum TesterGroupSubcommand {
    #[command(about = ListTesterGroups::META.about)]
    List(OpArgs<ListTesterGroups>),
    /// Create a tester group.
    Create(GroupCreateArgs),
    /// Rename a group, or add and remove members.
    Update(GroupUpdateArgs),
    /// Delete a tester group. Builds already sent stay installable.
    Delete(GroupDeleteArgs),
}

#[derive(Debug, Args)]
struct GroupCreateArgs {
    /// Group name, such as "QA" or "Leadership".
    #[arg(long)]
    name: String,

    /// A member, by email or user ID. Repeat for several.
    #[arg(long = "member", value_name = "EMAIL")]
    members: Vec<String>,

    #[command(flatten)]
    connection: ApiConnectionArgs,

    /// Print the saved group as JSON.
    #[arg(long, default_value = "false")]
    json: bool,
}

#[derive(Debug, Args)]
struct GroupUpdateArgs {
    /// The group, by name or ID.
    group: String,

    /// New name.
    #[arg(long)]
    name: Option<String>,

    /// Add a member, by email or user ID. Repeat for several.
    #[arg(long = "add", value_name = "EMAIL")]
    add: Vec<String>,

    /// Remove a member, by email or user ID. Repeat for several.
    #[arg(long = "remove", value_name = "EMAIL")]
    remove: Vec<String>,

    #[command(flatten)]
    connection: ApiConnectionArgs,

    /// Print the saved group as JSON.
    #[arg(long, default_value = "false")]
    json: bool,
}

#[derive(Debug, Args)]
struct GroupDeleteArgs {
    /// The group, by name or ID.
    group: String,

    /// Delete without asking. Required when no terminal is attached.
    #[arg(long, short = 'y', default_value = "false")]
    yes: bool,

    #[command(flatten)]
    connection: ApiConnectionArgs,

    /// Print `{"deleted": true}` as JSON.
    #[arg(long, default_value = "false")]
    json: bool,
}

#[derive(Debug, Args)]
pub(crate) struct RunnerListArgs {
    #[command(flatten)]
    connection: ApiConnectionArgs,

    /// Print the daemon's response as JSON.
    #[arg(long, default_value = "false")]
    json: bool,
}

pub(crate) async fn handle(args: TesterArgs) -> anyhow::Result<()> {
    let TesterSubcommand::Group(group) = args.command;
    match group.command {
        TesterGroupSubcommand::List(args) => ops::run(args).await,
        TesterGroupSubcommand::Create(args) => create_group(args).await,
        TesterGroupSubcommand::Update(args) => update_group(args).await,
        TesterGroupSubcommand::Delete(args) => delete_group(args).await,
    }
}

/// User IDs for members given by email or ID.
async fn resolve_users(api: &Api, members: &[String]) -> anyhow::Result<Vec<String>> {
    let mut ids = Vec::with_capacity(members.len());
    for member in members {
        let member = member.trim();
        if !member.contains('@') {
            ids.push(member.to_string());
            continue;
        }
        let mut url = api_url(api, &["users"])?;
        url.query_pairs_mut()
            .append_pair("q", member)
            .append_pair("limit", "100");
        let response = get(api, url, "user lookup").await?;
        let users: Vec<User> = decode(&response["users"], "user lookup")?;
        let user = users
            .into_iter()
            .find(|user| user.email.eq_ignore_ascii_case(member))
            .ok_or_else(|| {
                anyhow::anyhow!("no Oore user with email {member}; invite them first")
            })?;
        ids.push(user.id);
    }
    Ok(ids)
}

async fn save_group(
    api: &Api,
    id: Option<&str>,
    name: &str,
    member_ids: &[String],
) -> anyhow::Result<Value> {
    let body = json!({ "name": name, "member_user_ids": member_ids });
    match id {
        None => {
            call(
                api,
                reqwest::Method::POST,
                api_url(api, &["tester-groups"])?,
                Some(&body),
                "tester group create",
            )
            .await
        }
        Some(id) => {
            call(
                api,
                reqwest::Method::PUT,
                api_url(api, &["tester-groups", id])?,
                Some(&body),
                "tester group update",
            )
            .await
        }
    }
}

async fn create_group(args: GroupCreateArgs) -> anyhow::Result<()> {
    let name = args.name.trim();
    check_usage(!name.is_empty(), "--name must not be empty")?;
    let api = Api::connect(&args.connection)?;
    let member_ids = resolve_users(&api, &args.members).await?;
    let saved = save_group(&api, None, name, &member_ids).await?;
    if args.json {
        return print_json(&saved);
    }
    print!(
        "{}",
        tester::describe(&decode(&saved, "tester group create")?)
    );
    Ok(())
}

async fn update_group(args: GroupUpdateArgs) -> anyhow::Result<()> {
    let api = Api::connect(&args.connection)?;
    let group = tester::resolve(&api, &args.group).await.map_err(into_cli)?;
    let add = resolve_users(&api, &args.add).await?;
    let remove = resolve_users(&api, &args.remove).await?;
    let mut member_ids = group
        .members
        .iter()
        .map(|member| member.user_id.clone())
        .filter(|id| !remove.contains(id))
        .collect::<Vec<_>>();
    for id in add {
        if !member_ids.contains(&id) {
            member_ids.push(id);
        }
    }
    let name = args
        .name
        .as_deref()
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .unwrap_or(&group.name);
    let saved = save_group(&api, Some(&group.id), name, &member_ids).await?;
    if args.json {
        return print_json(&saved);
    }
    print!(
        "{}",
        tester::describe(&decode(&saved, "tester group update")?)
    );
    Ok(())
}

async fn delete_group(args: GroupDeleteArgs) -> anyhow::Result<()> {
    let api = Api::connect(&args.connection)?;
    let group = tester::resolve(&api, &args.group).await.map_err(into_cli)?;
    confirm(args.yes, &format!("Delete tester group {}?", group.name))?;
    call(
        &api,
        reqwest::Method::DELETE,
        api_url(&api, &["tester-groups", &group.id])?,
        None,
        "tester group delete",
    )
    .await?;
    if args.json {
        return print_json(&json!({ "deleted": true, "id": group.id }));
    }
    println!("Deleted tester group {}.", group.name);
    Ok(())
}

pub(crate) async fn list_runners(args: RunnerListArgs) -> anyhow::Result<()> {
    let api = Api::connect(&args.connection)?;
    let mut url = api_url(&api, &["runners"])?;
    url.query_pairs_mut().append_pair("limit", "100");
    let response = get(&api, url, "runner list").await?;
    if args.json {
        return print_json(&response);
    }
    let list: ListRunnersResponse = decode(&response, "runner list")?;
    if list.runners.is_empty() {
        println!("No runners. Register one with `oore runner register`.");
        return Ok(());
    }
    let rows = list
        .runners
        .iter()
        .map(|runner| {
            vec![
                runner.id.clone(),
                runner.name.clone(),
                runner.status.clone(),
                runner.labels.join(","),
                format_time(runner.last_heartbeat_at),
            ]
        })
        .collect::<Vec<_>>();
    admin_api::print_table(&["ID", "NAME", "STATUS", "LABELS", "LAST SEEN"], &rows);
    println!("{} of {} online.", list.online_total, list.total);
    Ok(())
}

//! `oore token create|list|rotate|revoke`: API tokens for agents and scripts,
//! without the web UI. On a Local Only host, `oore login` then
//! `oore token create` sets up an agent with no browser.

use std::collections::BTreeSet;
use std::io::Write as _;

use clap::{Args, Subcommand, ValueEnum};
use oore_contract::{
    ApiTokenSummary, CreateApiTokenResponse, CurrentToken, ListApiTokensResponse,
    TokenAbility as Ability, UserProfileResponse,
};
use serde_json::{Value, json};

use crate::admin_api::{self, api_url, call, confirm, decode, format_time, get_all, print_json};
use crate::build_commands::{Api, ApiConnectionArgs};
use crate::cli_contract::{CliError, check_usage, exit};

/// How long a token lives when `--expires` is not given.
const DEFAULT_EXPIRY: &str = "90d";

#[derive(Debug, Args)]
pub(crate) struct TokenArgs {
    #[command(subcommand)]
    pub(crate) command: TokenSubcommand,
}

#[derive(Debug, Subcommand)]
pub(crate) enum TokenSubcommand {
    /// Create an API token. It is printed once and never again.
    Create(TokenCreateArgs),
    /// List the API tokens you can see.
    List(TokenListArgs),
    /// Replace an API token with a new one that may do the same, and revoke
    /// the old one. The new token is printed once and never again.
    Rotate(TokenRotateArgs),
    /// Revoke an API token. Anything using it stops working at once.
    Revoke(TokenRevokeArgs),
}

#[derive(Debug, Clone, Copy, ValueEnum)]
pub(crate) enum TokenRole {
    Owner,
    Admin,
    /// Can build, read and share. The least role that can start builds.
    Developer,
    /// Can read builds and install them.
    QaViewer,
}

impl TokenRole {
    fn as_str(self) -> &'static str {
        match self {
            Self::Owner => "owner",
            Self::Admin => "admin",
            Self::Developer => "developer",
            Self::QaViewer => "qa_viewer",
        }
    }
}

/// What a token may do, on top of its role. `read` is always included.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub(crate) enum TokenAbility {
    /// Read apps, pipelines, builds, logs and releases.
    Read,
    /// Read people, settings, tokens, names of secrets and the audit log
    /// over MCP.
    ReadAdmin,
    /// Start, cancel and re-run builds, write release notes, send to testers.
    Build,
    /// Pause and halt store releases.
    ReleaseOperate,
    /// Raise, resume, complete, approve and promote store releases.
    ReleaseManage,
    /// Change pipelines, secrets, signing, members and settings.
    Manage,
}

impl TokenAbility {
    fn as_str(self) -> &'static str {
        match self {
            Self::Read => "read",
            Self::ReadAdmin => "read_admin",
            Self::Build => "build",
            Self::ReleaseOperate => "release_operate",
            Self::ReleaseManage => "release_manage",
            Self::Manage => "manage",
        }
    }
}

#[derive(Debug, Args)]
pub(crate) struct TokenCreateArgs {
    /// A name that says who or what uses the token, such as "release agent".
    #[arg(long)]
    name: String,

    /// The token's role, which cannot be above yours. Without it the token
    /// has your role, or the service account's when that is lower.
    #[arg(long, value_enum)]
    role: Option<TokenRole>,

    /// How long the token lives, such as 30d or 12h, or `never`.
    #[arg(long, default_value = DEFAULT_EXPIRY, value_name = "DURATION")]
    expires: String,

    /// Limit the token to this app. Repeat for several. Without it the
    /// token reaches every app you can.
    #[arg(long = "app", alias = "project", value_name = "APP")]
    apps: Vec<String>,

    /// What the token may do. Repeat for several. Without it the token may
    /// read and build. `read` is always included.
    #[arg(long = "ability", value_enum, value_name = "ABILITY")]
    abilities: Vec<TokenAbility>,

    /// Make the token for this service account, by name or ID, so it acts
    /// as the account rather than you. Owners and admins only.
    #[arg(long = "service-account", value_name = "NAME_OR_ID")]
    service_account: Option<String>,
    /// Ask a person first: calls that need this ability wait until a person
    /// approves them in Oore. Repeat for several. Gives the token the
    /// ability too. Not for `read`.
    #[arg(long = "ask-first", value_enum, value_name = "ABILITY")]
    ask_first: Vec<TokenAbility>,

    #[command(flatten)]
    connection: ApiConnectionArgs,

    /// Print the new token and its details as JSON.
    #[arg(long, default_value = "false")]
    json: bool,
}

#[derive(Debug, Args)]
pub(crate) struct TokenListArgs {
    /// Only tokens whose name contains this.
    #[arg(long)]
    search: Option<String>,

    #[command(flatten)]
    connection: ApiConnectionArgs,

    /// Print the daemon's response as JSON.
    #[arg(long, default_value = "false")]
    json: bool,
}

#[derive(Debug, Args)]
pub(crate) struct TokenRotateArgs {
    /// ID of the token to replace, from `oore token list`.
    token_id: String,

    /// How long the new token lives, such as 30d or 12h, or `never`.
    /// Without it, as long as the old one was made for.
    #[arg(long, value_name = "DURATION")]
    expires: Option<String>,

    /// Leave the old token working, to revoke it once nothing uses it.
    #[arg(long, default_value = "false")]
    keep_old: bool,

    /// Rotate without asking. Required when no terminal is attached, unless
    /// the old token is kept.
    #[arg(long, short = 'y', default_value = "false")]
    yes: bool,

    #[command(flatten)]
    connection: ApiConnectionArgs,

    /// Print the new token and its details as JSON.
    #[arg(long, default_value = "false")]
    json: bool,
}

#[derive(Debug, Args)]
pub(crate) struct TokenRevokeArgs {
    /// ID of the token to revoke, from `oore token list`.
    token_id: String,

    /// Revoke without asking. Required when no terminal is attached.
    #[arg(long, short = 'y', default_value = "false")]
    yes: bool,

    #[command(flatten)]
    connection: ApiConnectionArgs,

    /// Print the daemon's response as JSON.
    #[arg(long, default_value = "false")]
    json: bool,
}

/// The token's expiry as Unix seconds, or `None` for `never`.
fn expires_at(value: &str, now: i64) -> anyhow::Result<Option<i64>> {
    let value = value.trim();
    if value.eq_ignore_ascii_case("never") {
        return Ok(None);
    }
    let duration = humantime::parse_duration(value).map_err(|error| {
        CliError::usage(format!(
            "--expires must be a duration such as 90d or 12h, or never: {error}"
        ))
    })?;
    check_usage(duration.as_secs() > 0, "--expires must be longer than zero")?;
    let seconds = i64::try_from(duration.as_secs()).unwrap_or(i64::MAX);
    Ok(Some(now.saturating_add(seconds)))
}

pub(crate) async fn handle(args: TokenArgs) -> anyhow::Result<()> {
    match args.command {
        TokenSubcommand::Create(args) => create(args).await,
        TokenSubcommand::List(args) => list(args).await,
        TokenSubcommand::Rotate(args) => rotate(args).await,
        TokenSubcommand::Revoke(args) => revoke(args).await,
    }
}

fn create_body(args: &TokenCreateArgs, name: &str, now: i64) -> anyhow::Result<Value> {
    let mut body = json!({ "name": name });
    if let Some(role) = args.role {
        body["role"] = json!(role.as_str());
    }
    if let Some(at) = expires_at(&args.expires, now)? {
        body["expires_at"] = json!(at);
    }
    let apps = args
        .apps
        .iter()
        .map(|app| app.trim())
        .filter(|app| !app.is_empty())
        .collect::<Vec<_>>();
    if !apps.is_empty() {
        body["project_ids"] = json!(apps);
    }
    if args
        .ask_first
        .iter()
        .any(|ability| matches!(ability, TokenAbility::Read | TokenAbility::ReadAdmin))
    {
        return Err(CliError::usage(
            "--ask-first read is not possible: reading never waits for a person",
        )
        .into());
    }
    if !args.abilities.is_empty() || !args.ask_first.is_empty() {
        // Without --ability the token reads and builds; asking first for an
        // ability also gives it.
        let chosen: Vec<TokenAbility> = if args.abilities.is_empty() {
            vec![TokenAbility::Read, TokenAbility::Build]
        } else {
            args.abilities.clone()
        };
        let mut abilities = Vec::new();
        for ability in chosen.iter().chain(&args.ask_first) {
            if !abilities.contains(&ability.as_str()) {
                abilities.push(ability.as_str());
            }
        }
        body["abilities"] = json!(abilities);
    }
    if !args.ask_first.is_empty() {
        let mut gated = Vec::new();
        for ability in &args.ask_first {
            if !gated.contains(&ability.as_str()) {
                gated.push(ability.as_str());
            }
        }
        body["approval_abilities"] = json!(gated);
    }
    Ok(body)
}

async fn create(args: TokenCreateArgs) -> anyhow::Result<()> {
    let name = args.name.trim();
    check_usage(!name.is_empty(), "--name must not be empty")?;
    let mut body = create_body(&args, name, chrono::Utc::now().timestamp())?;
    let api = Api::connect(&args.connection)?;
    if let Some(apps) = body["project_ids"].as_array_mut() {
        for app in apps {
            *app = json!(crate::ops::app_id(&api, app.as_str().unwrap_or_default()).await?);
        }
    }
    if let Some(account) = args
        .service_account
        .as_deref()
        .map(str::trim)
        .filter(|a| !a.is_empty())
    {
        body["service_account_id"] = json!(resolve_service_account(&api, account).await?);
    }
    let created = call(
        &api,
        reqwest::Method::POST,
        api_url(&api, &["api-tokens"])?,
        Some(&body),
        "token create",
    )
    .await?;
    if args.json {
        return print_json(&created);
    }
    print_created(&created)
}

/// Says what was made on stderr, and prints the token on stdout.
fn print_created(created: &Value) -> anyhow::Result<()> {
    let token: CreateApiTokenResponse = decode(created, "token create")?;
    note(&format!(
        "Created token \"{}\" ({}), role {}, expires {}.\n\
         Copy it now. Oore shows it only once. Agents read it from OORE_TOKEN.",
        token.name,
        token.id,
        token.role,
        token
            .expires_at
            .map(|at| format_time(Some(at)))
            .unwrap_or_else(|| "never".to_string())
    ));
    // Only the token goes to stdout, so `$(oore token create ...)` captures it.
    let mut stdout = std::io::stdout().lock();
    writeln!(stdout, "{}", token.token)
        .and_then(|()| stdout.flush())
        .map_err(|error| not_printed(&error))
}

/// The token went nowhere. Not the io::Error itself: a closed pipe would
/// count as success.
fn not_printed(error: &dyn std::fmt::Display) -> anyhow::Error {
    anyhow::anyhow!("the token could not be printed: {error}")
}

/// A line for the person. The command's result does not hang on it.
fn note(text: &str) {
    let _ = writeln!(std::io::stderr(), "{text}");
}

/// The ID of the service account named `wanted` (or with that ID).
async fn resolve_service_account(api: &Api, wanted: &str) -> anyhow::Result<String> {
    let mut url = api_url(api, &["users"])?;
    url.query_pairs_mut().append_pair("kind", "service");
    let listed = get_all(api, url, "users", "service account lookup").await?;
    let accounts = listed["users"].as_array().cloned().unwrap_or_default();
    pick_service_account(&accounts, wanted).ok_or_else(|| {
        CliError::usage(format!(
            "no service account named or with ID {wanted}; create one with `oore user create-service-account`"
        ))
        .into()
    })
}

fn pick_service_account(accounts: &[Value], wanted: &str) -> Option<String> {
    accounts
        .iter()
        .find(|a| a["id"].as_str() == Some(wanted))
        .or_else(|| {
            accounts.iter().find(|a| {
                a["display_name"]
                    .as_str()
                    .is_some_and(|name| name.eq_ignore_ascii_case(wanted))
            })
        })
        .and_then(|a| a["id"].as_str().map(str::to_string))
}

async fn list(args: TokenListArgs) -> anyhow::Result<()> {
    let api = Api::connect(&args.connection)?;
    let mut url = api_url(&api, &["api-tokens"])?;
    if let Some(search) = args
        .search
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        url.query_pairs_mut().append_pair("q", search);
    }
    let response = get_all(&api, url, "tokens", "token list").await?;
    if args.json {
        return print_json(&response);
    }
    let list: ListApiTokensResponse = decode(&response, "token list")?;
    if list.tokens.is_empty() {
        println!("No API tokens. Create one with `oore token create --name <name>`.");
        return Ok(());
    }
    let rows = list
        .tokens
        .iter()
        .map(|token| {
            let state = if token.is_revoked {
                "revoked"
            } else if token.is_expired {
                "expired"
            } else {
                "active"
            };
            vec![
                token.id.clone(),
                token.name.clone(),
                token.role.clone(),
                access_label(token.abilities.as_slice(), token.project_ids.len()),
                state.to_string(),
                token
                    .expires_at
                    .map(|at| format_time(Some(at)))
                    .unwrap_or_else(|| "never".to_string()),
                format_time(token.last_used_at),
                token.created_by_email.clone(),
            ]
        })
        .collect::<Vec<_>>();
    admin_api::print_table(
        &[
            "ID",
            "NAME",
            "ROLE",
            "CAN",
            "STATE",
            "EXPIRES",
            "LAST USED",
            "CREATED BY",
        ],
        &rows,
    );
    Ok(())
}

/// "read, build on 2 apps" from a listed token's abilities and apps.
fn access_label(abilities: &[oore_contract::TokenAbility], apps: usize) -> String {
    let abilities = match abilities {
        [] => "role".to_string(),
        abilities => abilities
            .iter()
            .map(|ability| ability.as_str())
            .collect::<Vec<_>>()
            .join(", "),
    };
    match apps {
        0 => abilities,
        1 => format!("{abilities} on 1 app"),
        apps => format!("{abilities} on {apps} apps"),
    }
}

/// The request for a token that may do what `old` may, and nothing more.
/// `me` is the ID of who asks.
fn rotated_body(
    old: &ApiTokenSummary,
    me: &str,
    expires: Option<&str>,
    now: i64,
) -> anyhow::Result<Value> {
    let refuse = |why: &str, hint: &str| Err(CliError::usage(why).with_hint(hint).into());
    if old.is_revoked {
        return refuse(
            "the token is revoked, so there is nothing to replace",
            "Make a new one with `oore token create`.",
        );
    }
    if old.mcp_only {
        return refuse(
            "an app got this token by signing in, and only the app can replace it",
            "Connect the app to Oore again, then revoke the old token.",
        );
    }
    if !old.abilities_chosen {
        return refuse(
            "the token is from before abilities, so it does not say what it is for",
            "Make a new one with `oore token create --ability ...`, then revoke this one.",
        );
    }
    if !old.service_account && old.created_by != me {
        return refuse(
            "the token belongs to someone else, and the new one would act as you",
            "Its owner can rotate it.",
        );
    }
    let mut body = json!({
        "name": old.name,
        "role": old.role,
        "abilities": old.abilities,
        "approval_abilities": old.approval_abilities,
    });
    if !old.project_ids.is_empty() {
        body["project_ids"] = json!(old.project_ids);
    }
    if old.service_account {
        body["service_account_id"] = json!(old.created_by);
    }
    let expires_at = match expires {
        Some(expires) => expires_at(expires, now)?,
        None => old
            .expires_at
            .map(|at| now.saturating_add((at - old.created_at).max(1))),
    };
    if let Some(at) = expires_at {
        body["expires_at"] = json!(at);
    }
    Ok(body)
}

/// Whether standard output goes nowhere. Rust opens the null device in place
/// of a closed one.
fn output_is_dropped() -> bool {
    #[cfg(unix)]
    {
        use std::os::fd::AsFd as _;
        use std::os::unix::fs::MetadataExt as _;
        let out = std::io::stdout().as_fd().try_clone_to_owned();
        let out = out.and_then(|fd| std::fs::File::from(fd).metadata());
        let null = std::fs::metadata("/dev/null");
        matches!((out, null), (Ok(out), Ok(null)) if null.rdev() != 0 && out.rdev() == null.rdev())
    }
    #[cfg(not(unix))]
    false
}

async fn rotate(args: TokenRotateArgs) -> anyhow::Result<()> {
    if output_is_dropped() {
        return Err(CliError::usage(
            "the new token is shown once, on standard output, which goes nowhere here",
        )
        .into());
    }
    let id = args.token_id.trim();
    let api = Api::connect(&args.connection)?;
    let url = api_url(&api, &["api-tokens"])?;
    let listed = get_all(&api, url.clone(), "tokens", "token list").await?;
    let listed: ListApiTokensResponse = decode(&listed, "token list")?;
    let old = listed
        .tokens
        .iter()
        .find(|token| token.id == id)
        .ok_or_else(|| {
            CliError::new(
                exit::NOT_FOUND,
                "not_found",
                format!("no token has the ID {id}"),
            )
            .with_hint("List them with `oore token list`.")
        })?;
    let me: UserProfileResponse = api.get("/v1/users/me", "profile lookup").await?;
    if me.token.as_ref().is_some_and(|token| token.id == old.id) {
        return Err(CliError::usage(
            "a token cannot replace itself: one it makes ends when it does",
        )
        .with_hint("Sign in with `oore login`, or pass another token with --token.")
        .into());
    }
    let now = chrono::Utc::now().timestamp();
    let body = rotated_body(old, &me.user.id, args.expires.as_deref(), now)?;
    if let Some(ends) = me.token.as_ref().and_then(|token| token.expires_at)
        && body["expires_at"].as_i64().is_none_or(|at| ends < at)
    {
        return Err(CliError::usage(format!(
            "the token you signed in with ends {}, before the new one would",
            format_time(Some(ends))
        ))
        .with_hint("Sign in with `oore login`, or ask for a shorter life with --expires.")
        .into());
    }
    if let Some(why) = me
        .token
        .as_ref()
        .and_then(|token| signer_narrows(token, old))
    {
        return Err(CliError::usage(format!(
            "the token you signed in with cannot do this: {why}"
        ))
        .with_hint("Sign in with `oore login`, or pass another token with --token.")
        .into());
    }
    if !args.keep_old {
        confirm(
            args.yes,
            &format!(
                "Replace token \"{}\"? Anything using the old one stops working.",
                old.name
            ),
        )?;
    }
    let mut created = call(
        &api,
        reqwest::Method::POST,
        url,
        Some(&body),
        "token create",
    )
    .await
    .map_err(|error| {
        // Sent, but the answer got lost: the token may be there.
        let lost = crate::cli_contract::describe_failure(&error);
        if lost.code == "daemon_unreachable" && lost.retryable.is_none() {
            return CliError::new(
                exit::FAILED,
                "new_token_unknown",
                format!(
                    "the old token still works, but a new one that nobody has may exist: {}",
                    lost.message
                ),
            )
            .with_hint("Look with `oore token list` and revoke it before you rotate again.")
            .into();
        }
        error
    })?;
    let shown = if !same_limits(&created, &body) {
        Err(CliError::new(
            exit::FAILED,
            "narrower_token",
            "the token you signed in with can only make one that may do less",
        )
        .with_hint("Sign in with `oore login`, or pass another token with --token.")
        .into())
    } else if args.json {
        created["replaces"] = json!({ "id": id });
        print_json(&created).map_err(|error| not_printed(&error))
    } else {
        print_created(&created)
    };
    // The new token is shown only here, so the old one ends after it is out.
    if let Err(error) = shown {
        let made = created["id"].as_str().unwrap_or_default();
        let url = api_url(&api, &["api-tokens", made])?;
        let what = "token revoke";
        let undone = call(&api, reqwest::Method::DELETE, url, None, what).await;
        return Err(error.context(match undone {
            Ok(_) => "the old token still works".to_string(),
            Err(_) => format!(
                "the old token still works, and so does the new one, {made}, which nobody has: revoke it"
            ),
        }));
    }
    if args.keep_old {
        note(&format!(
            "The old token {id} still works. End it with `oore token revoke {id}`."
        ));
        return Ok(());
    }
    let url = api_url(&api, &["api-tokens", id])?;
    let revoked = call(&api, reqwest::Method::DELETE, url, None, "token revoke").await;
    if let Err(error) = revoked {
        let why = crate::cli_contract::describe_failure(&error).message;
        let message = format!("the new token was made, but the old one may still work: {why}");
        // Rotating again would make one more token.
        let error = CliError::new(exit::FAILED, "old_token_not_revoked", message);
        let hint = format!("Do not rotate again. End the old one with `oore token revoke {id}`.");
        return Err(error.with_hint(hint).into());
    }
    note(&format!("Revoked the old token {id}."));
    Ok(())
}

async fn revoke(args: TokenRevokeArgs) -> anyhow::Result<()> {
    let id = args.token_id.trim();
    confirm(
        args.yes,
        &format!("Revoke token {id}? Anything using it stops working."),
    )?;
    let api = Api::connect(&args.connection)?;
    let response = call(
        &api,
        reqwest::Method::DELETE,
        api_url(&api, &["api-tokens", id])?,
        None,
        "token revoke",
    )
    .await?;
    if args.json {
        return print_json(&response);
    }
    println!("Revoked token {id}.");
    Ok(())
}

/// Why a token made with `signer` would not be the same as `old`. The API
/// hands the limits of the token that asks on to the one it makes.
fn signer_narrows(signer: &CurrentToken, old: &ApiTokenSummary) -> Option<&'static str> {
    if signer.approval_abilities.contains(&Ability::Manage) {
        return Some("it asks a person before it makes a token, and nobody would see the new one");
    }
    let reaches = |id: &String| signer.apps.iter().any(|app| &app.id == id);
    if !signer.apps.is_empty()
        && (old.project_ids.is_empty() || !old.project_ids.iter().all(reaches))
    {
        return Some("it reaches fewer apps than the token to replace");
    }
    let adds_a_gate = signer.approval_abilities.iter().any(|ability| {
        old.abilities.contains(ability) && !old.approval_abilities.contains(ability)
    });
    adds_a_gate.then_some("it asks a person first for more than the token to replace does")
}

/// Whether the token that was made may do what was asked for. Checked on the
/// answer too, for a daemon that does not describe the token in use.
fn same_limits(created: &Value, asked: &Value) -> bool {
    let set = |value: &Value| -> BTreeSet<String> {
        let items = value.as_array().into_iter().flatten();
        items
            .filter_map(|v| v.as_str().map(str::to_string))
            .collect()
    };
    created["role"] == asked["role"]
        && created["expires_at"] == asked["expires_at"]
        && ["abilities", "approval_abilities", "project_ids"]
            .iter()
            .all(|key| set(&created[key]) == set(&asked[key]))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn apps_and_abilities_are_sent_only_when_given() {
        use oore_contract::TokenAbility::{Build, Read};
        let args = |apps: Vec<&str>, abilities: Vec<TokenAbility>| TokenCreateArgs {
            name: "agent".into(),
            role: None,
            expires: "never".into(),
            apps: apps.into_iter().map(str::to_string).collect(),
            abilities,
            service_account: None,
            ask_first: vec![],
            connection: ApiConnectionArgs::default(),
            json: false,
        };
        let plain = create_body(&args(vec![], vec![]), "agent", 0).unwrap();
        assert_eq!(plain, json!({ "name": "agent" }));
        let mut tester = args(vec![], vec![]);
        tester.role = Some(TokenRole::QaViewer);
        let tester = create_body(&tester, "agent", 0).unwrap();
        assert_eq!(tester["role"], "qa_viewer");
        let narrow = create_body(
            &args(
                vec!["proj_1", " "],
                vec![
                    TokenAbility::Build,
                    TokenAbility::ReleaseOperate,
                    TokenAbility::Build,
                ],
            ),
            "agent",
            0,
        )
        .unwrap();
        assert_eq!(narrow["project_ids"], json!(["proj_1"]));
        assert_eq!(narrow["abilities"], json!(["build", "release_operate"]));
        let mut gated = args(vec![], vec![]);
        gated.ask_first = vec![TokenAbility::ReleaseManage];
        let gated = create_body(&gated, "agent", 0).unwrap();
        assert_eq!(
            gated["abilities"],
            json!(["read", "build", "release_manage"])
        );
        assert_eq!(gated["approval_abilities"], json!(["release_manage"]));
        let mut reading = args(vec![], vec![]);
        reading.ask_first = vec![TokenAbility::Read];
        assert!(create_body(&reading, "agent", 0).is_err());
        assert_eq!(access_label(&[Read, Build], 2), "read, build on 2 apps");
        assert_eq!(access_label(&[], 0), "role");

        let accounts = [
            json!({"id": "u1", "display_name": "deploy-bot"}),
            json!({"id": "u2", "display_name": "release-agent"}),
        ];
        assert_eq!(
            pick_service_account(&accounts, "Deploy-Bot").as_deref(),
            Some("u1")
        );
        assert_eq!(pick_service_account(&accounts, "u2").as_deref(), Some("u2"));
        assert_eq!(pick_service_account(&accounts, "nobody"), None);
    }

    #[test]
    fn a_rotated_token_may_do_what_the_old_one_may() {
        let old = |change: Value| -> ApiTokenSummary {
            let mut token = json!({
                "id": "t1", "name": "agent", "prefix": "oore_1", "role": "developer",
                "created_by": "u1", "created_by_email": "a@example.com",
                "created_at": 1_000, "expires_at": 1_000 + 30 * 86_400,
                "is_expired": true, "is_revoked": false,
                "abilities": ["read", "build", "release_manage"], "abilities_chosen": true,
                "approval_abilities": ["release_manage"], "project_ids": ["p1"],
            });
            for (key, value) in change.as_object().unwrap() {
                token[key] = value.clone();
            }
            serde_json::from_value(token).unwrap()
        };
        let now = 9_000_000;
        assert_eq!(
            rotated_body(&old(json!({})), "u1", None, now).unwrap(),
            json!({
                "name": "agent", "role": "developer",
                "abilities": ["read", "build", "release_manage"],
                "approval_abilities": ["release_manage"], "project_ids": ["p1"],
                "expires_at": now + 30 * 86_400,
            })
        );
        let forever = old(json!({"expires_at": null, "project_ids": []}));
        let body = rotated_body(&forever, "u1", None, now).unwrap();
        assert!(body.get("expires_at").is_none() && body.get("project_ids").is_none());
        let body = rotated_body(&forever, "u1", Some("1d"), now).unwrap();
        assert_eq!(body["expires_at"], now + 86_400);
        let account = old(json!({"service_account": true}));
        let body = rotated_body(&account, "someone", None, now).unwrap();
        assert_eq!(body["service_account_id"], "u1");

        // Each of these would make a token that may do more, or acts as
        // someone else.
        assert!(rotated_body(&old(json!({})), "someone", None, now).is_err());
        for change in ["is_revoked", "mcp_only"] {
            assert!(rotated_body(&old(json!({change: true})), "u1", None, now).is_err());
        }
        assert!(rotated_body(&old(json!({"abilities_chosen": false})), "u1", None, now).is_err());
    }

    #[test]
    fn a_narrower_token_does_not_replace_a_wider_one() {
        let old = |apps: Value| -> ApiTokenSummary {
            serde_json::from_value(json!({
                "id": "t1", "name": "agent", "prefix": "oore_1", "role": "owner",
                "created_by": "u1", "created_by_email": "a@example.com",
                "created_at": 1, "is_expired": false, "is_revoked": false,
                "abilities": ["read", "build"], "project_ids": apps,
            }))
            .unwrap()
        };
        let signer = |gates: Value, apps: &[&str]| -> CurrentToken {
            let apps: Vec<Value> = apps.iter().map(|id| json!({"id": id})).collect();
            serde_json::from_value(json!({
                "id": "s", "name": "s", "role": "owner", "abilities": ["read", "build", "manage"],
                "abilities_chosen": true, "approval_abilities": gates, "apps": apps,
                "mcp_only": false,
            }))
            .unwrap()
        };
        let refused = |gates, apps: &[&str], old_apps| {
            signer_narrows(&signer(gates, apps), &old(old_apps)).is_some()
        };
        assert!(!refused(json!([]), &[], json!([])));
        assert!(!refused(json!([]), &["a", "b"], json!(["a"])));
        assert!(refused(json!([]), &["a"], json!([])));
        assert!(refused(json!([]), &["a"], json!(["a", "b"])));
        assert!(refused(json!(["build"]), &[], json!([])));
        assert!(refused(json!(["manage"]), &[], json!([])));
        assert!(!refused(json!(["release_manage"]), &[], json!([])));

        let asked =
            json!({"role": "owner", "abilities": ["read", "build"], "approval_abilities": []});
        let made = json!({"role": "owner", "abilities": ["build", "read"], "approval_abilities": [], "project_ids": []});
        assert!(same_limits(&made, &asked));
        for (key, value) in [
            ("project_ids", json!(["a"])),
            ("approval_abilities", json!(["build"])),
            ("role", json!("developer")),
            ("expires_at", json!(5)),
        ] {
            let mut made = made.clone();
            made[key] = value;
            assert!(!same_limits(&made, &asked), "{key}");
        }
    }

    #[test]
    fn expiry_defaults_to_ninety_days_and_never_means_none() {
        assert_eq!(
            expires_at(DEFAULT_EXPIRY, 1_000).unwrap(),
            Some(1_000 + 90 * 86_400)
        );
        assert_eq!(expires_at("12h", 0).unwrap(), Some(12 * 3_600));
        assert_eq!(expires_at("Never", 0).unwrap(), None);
        assert!(expires_at("soon", 0).is_err());
    }
}

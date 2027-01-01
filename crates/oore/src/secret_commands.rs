//! `oore secret list|set|delete`: encrypted secrets for an instance, an app
//! or a pipeline. Values are read from standard input, a file or a variable,
//! never from an argument, and never printed.

use std::path::PathBuf;

use clap::{Args, Subcommand};
use oore_contract::ListSecretsResponse;
use serde_json::json;

use crate::admin_api::{
    self, SecretSource, api_url, call, confirm, decode, format_time, get, print_json,
};
use crate::build_commands::{Api, ApiConnectionArgs};
use crate::cli_contract::{CliError, check_usage};
use crate::ops;

#[derive(Debug, Args)]
pub(crate) struct SecretArgs {
    #[command(subcommand)]
    pub(crate) command: SecretSubcommand,
}

#[derive(Debug, Subcommand)]
pub(crate) enum SecretSubcommand {
    /// List secret names in a scope. Values are never shown.
    List(SecretListArgs),
    /// Create a secret, or replace its value if it exists. The value comes
    /// from standard input unless --file or --from-env says otherwise.
    Set(SecretSetArgs),
    /// Delete a secret. Builds that read it fail until it is set again.
    Delete(SecretDeleteArgs),
}

/// Which secrets: the instance's without a flag.
#[derive(Debug, Args)]
pub(crate) struct SecretScopeArgs {
    /// An app's secrets, shared by its pipelines.
    #[arg(
        long = "app",
        alias = "project",
        value_name = "APP",
        conflicts_with = "pipeline"
    )]
    app: Option<String>,

    /// One pipeline's secrets, by name (Kite/Android) or ID.
    #[arg(long, value_name = "PIPELINE")]
    pipeline: Option<String>,
}

impl SecretScopeArgs {
    /// The path of the scope's secrets, once its app or pipeline is found.
    async fn path(&self, api: &Api) -> anyhow::Result<Vec<String>> {
        let owned = |segments: &[&str]| segments.iter().map(|s| (*s).to_string()).collect();
        Ok(match (&self.app, &self.pipeline) {
            (Some(app), _) => owned(&["projects", &ops::app_id(api, app).await?, "secrets"]),
            (None, Some(pipeline)) => {
                let id = ops::pipeline_id(api, pipeline, None).await?;
                owned(&["pipelines", &id, "secrets"])
            }
            (None, None) => owned(&["secrets"]),
        })
    }

    fn label(&self) -> String {
        match (&self.app, &self.pipeline) {
            (Some(app), _) => format!("app {app}"),
            (None, Some(pipeline)) => format!("pipeline {pipeline}"),
            (None, None) => "this instance".to_string(),
        }
    }
}

#[derive(Debug, Args)]
pub(crate) struct SecretListArgs {
    #[command(flatten)]
    scope: SecretScopeArgs,

    #[command(flatten)]
    connection: ApiConnectionArgs,

    /// Print the daemon's response as JSON.
    #[arg(long, default_value = "false")]
    json: bool,
}

#[derive(Debug, Args)]
pub(crate) struct SecretSetArgs {
    /// Secret name, as `${{ secrets.NAME }}` reads it.
    name: String,

    #[command(flatten)]
    scope: SecretScopeArgs,

    /// Read the value from a file.
    #[arg(long, value_name = "PATH", conflicts_with = "from_env")]
    file: Option<PathBuf>,

    /// Read the value from this environment variable.
    #[arg(long, value_name = "VAR")]
    from_env: Option<String>,

    #[command(flatten)]
    connection: ApiConnectionArgs,

    /// Print the saved secret (without its value) as JSON.
    #[arg(long, default_value = "false")]
    json: bool,
}

#[derive(Debug, Args)]
pub(crate) struct SecretDeleteArgs {
    /// Secret name.
    name: String,

    #[command(flatten)]
    scope: SecretScopeArgs,

    /// Delete without asking. Required when no terminal is attached.
    #[arg(long, short = 'y', default_value = "false")]
    yes: bool,

    #[command(flatten)]
    connection: ApiConnectionArgs,

    /// Print the daemon's response as JSON.
    #[arg(long, default_value = "false")]
    json: bool,
}

pub(crate) async fn handle(args: SecretArgs) -> anyhow::Result<()> {
    match args.command {
        SecretSubcommand::List(args) => list(args).await,
        SecretSubcommand::Set(args) => set(args).await,
        SecretSubcommand::Delete(args) => delete(args).await,
    }
}

/// The address of a scope's secrets, or of the one called `name`.
async fn secrets_url(
    api: &Api,
    scope: &SecretScopeArgs,
    name: Option<&str>,
) -> anyhow::Result<url::Url> {
    let path = scope.path(api).await?;
    let path: Vec<&str> = path.iter().map(String::as_str).chain(name).collect();
    api_url(api, &path)
}

async fn list(args: SecretListArgs) -> anyhow::Result<()> {
    let api = Api::connect(&args.connection)?;
    let url = secrets_url(&api, &args.scope, None).await?;
    let response = get(&api, url, "secret list").await?;
    if args.json {
        return print_json(&response);
    }
    let list: ListSecretsResponse = decode(&response, "secret list")?;
    if list.secrets.is_empty() {
        println!("No secrets for {}.", args.scope.label());
        return Ok(());
    }
    let rows = list
        .secrets
        .iter()
        .map(|secret| {
            vec![
                secret.name.clone(),
                serde_json::to_value(secret.scope)
                    .ok()
                    .and_then(|value| value.as_str().map(str::to_string))
                    .unwrap_or_default(),
                format_time(Some(secret.updated_at)),
            ]
        })
        .collect::<Vec<_>>();
    admin_api::print_table(&["NAME", "SCOPE", "UPDATED"], &rows);
    Ok(())
}

async fn set(args: SecretSetArgs) -> anyhow::Result<()> {
    let name = args.name.trim();
    check_usage(!name.is_empty(), "the secret name must not be empty")?;
    let source = match (&args.file, &args.from_env) {
        (Some(path), _) => SecretSource::File(path),
        (None, Some(var)) => SecretSource::Env(var),
        (None, None) => SecretSource::Stdin,
    };
    let value = admin_api::read_secret(source, &format!("Value for {name}"))?;
    let api = Api::connect(&args.connection)?;
    let url = secrets_url(&api, &args.scope, None).await?;
    let created = call(
        &api,
        reqwest::Method::POST,
        url,
        Some(&json!({ "name": name, "value": value })),
        "secret create",
    )
    .await;
    let (saved, verb) = match created {
        Ok(saved) => (saved, "Created"),
        Err(error)
            if error
                .downcast_ref::<CliError>()
                .is_some_and(|failure| failure.status == Some(409)) =>
        {
            let named_url = secrets_url(&api, &args.scope, Some(name)).await?;
            let rotated = call(
                &api,
                reqwest::Method::PUT,
                named_url,
                Some(&json!({ "value": value })),
                "secret update",
            )
            .await?;
            (rotated, "Updated")
        }
        Err(error) => return Err(error),
    };
    if args.json {
        return print_json(&saved);
    }
    println!("{verb} secret {name} for {}.", args.scope.label());
    Ok(())
}

async fn delete(args: SecretDeleteArgs) -> anyhow::Result<()> {
    let name = args.name.trim();
    confirm(
        args.yes,
        &format!("Delete secret {name} from {}?", args.scope.label()),
    )?;
    let api = Api::connect(&args.connection)?;
    let named_url = secrets_url(&api, &args.scope, Some(name)).await?;
    let response = call(
        &api,
        reqwest::Method::DELETE,
        named_url,
        None,
        "secret delete",
    )
    .await?;
    if args.json {
        return print_json(&response);
    }
    println!("Deleted secret {name} from {}.", args.scope.label());
    Ok(())
}

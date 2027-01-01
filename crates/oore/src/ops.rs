//! Runs the operations of `oore-ops` as commands: `--json` prints the full
//! answer, and without it the operation's own text.

use anyhow::Context as _;
use clap::Args;
use oore_ops::{Act, BoxFuture, Cx, Events, Method, Op, OpError, Request, ServerEvent};
use serde_json::Value;

use crate::build_commands::{Api, ApiConnectionArgs, api_failure};
use crate::build_logs::SseParser;
use crate::cli_contract::{CliError, exit, exit_for_status, print_json};
use crate::release_commands::{dry_run_plan, print_plan};

/// How often to check on something when `--interval` does not say.
const POLL: std::time::Duration = std::time::Duration::from_secs(10);

/// An operation's own arguments, and what every command takes.
#[derive(Debug, Args)]
pub(crate) struct OpArgs<T: Args> {
    #[command(flatten)]
    pub(crate) op: T,

    #[command(flatten)]
    pub(crate) connection: ApiConnectionArgs,

    /// Print the answer as JSON.
    #[arg(long)]
    pub(crate) json: bool,
}

pub(crate) async fn run<T: Op>(args: OpArgs<T>) -> anyhow::Result<()> {
    let api = Api::connect(&args.connection)?;
    let out = answer(&api, &args.op).await?;
    if args.json {
        print_json(&out)?;
    } else {
        print!("{}", args.op.text(&out));
    }
    settle(&args.op, &out)
}

/// What a command takes that changes something people see.
#[derive(Debug, Args)]
pub(crate) struct ActArgs<T: Args> {
    #[command(flatten)]
    pub(crate) op: T,

    /// Print what would be sent and what is known about it now, and change
    /// nothing.
    #[arg(long)]
    pub(crate) dry_run: bool,

    /// Go ahead without asking. Required when no terminal is attached.
    #[arg(long, short = 'y')]
    pub(crate) yes: bool,

    /// When the token must ask a person first, wait for their answer
    /// instead of exiting 2.
    #[arg(long)]
    pub(crate) wait: bool,

    #[command(flatten)]
    pub(crate) connection: ApiConnectionArgs,

    /// Print the answer as JSON.
    #[arg(long)]
    pub(crate) json: bool,
}

/// Says what an operation would do and asks before it does it.
pub(crate) async fn act<T: Act>(args: ActArgs<T>) -> anyhow::Result<()>
where
    T::Out: serde::de::DeserializeOwned,
{
    crate::approval_wait::wait_for_approval(args.wait);
    let api = Api::connect(&args.connection)?;
    let cx = context(&api);
    let plan = args.op.plan(&cx, args.dry_run).await.map_err(into_cli)?;
    let request = plan.request;
    if args.dry_run {
        let method = format!("{:?}", request.method).to_uppercase();
        let body = request.body.unwrap_or_default();
        let plan = dry_run_plan(&method, &request.path, &body, Value::Object(plan.state));
        return print_plan(&plan, args.json);
    }
    crate::admin_api::confirm(args.yes, &plan.question)?;
    let out: T::Out = cx.api.read(request).await.map_err(into_cli)?;
    if args.json {
        print_json(&out)?;
    } else {
        print!("{}", args.op.text(&out));
    }
    settle(&args.op, &out)
}

pub(crate) fn context(api: &Api) -> Cx<'_> {
    Cx {
        api,
        longest_wait: None,
        poll: POLL,
        here: crate::here::repository(),
        report: &|_, _| Ok(()),
    }
}

/// Runs an operation that reports nothing on the way.
pub(crate) async fn answer<T: Op>(api: &Api, op: &T) -> anyhow::Result<T::Out> {
    op.run(&context(api)).await.map_err(into_cli)
}

/// Runs an operation that says what happens as it happens: one JSON line per
/// change, then the answer as the last line.
pub(crate) async fn follow<T: Op>(
    api: &Api,
    op: &T,
    poll: std::time::Duration,
    json: bool,
) -> anyhow::Result<()> {
    let cx = Cx {
        api,
        longest_wait: None,
        poll,
        here: crate::here::repository(),
        report: &|line, text| {
            print_line(if json { line } else { text }).map_err(|error| from_cli(error.into()))
        },
    };
    let out = op.run(&cx).await.map_err(into_cli)?;
    if json {
        print_line(&serde_json::to_string(&out)?)?;
    } else {
        print!("{}", op.text(&out));
    }
    settle(op, &out)
}

fn print_line(line: &str) -> std::io::Result<()> {
    use std::io::Write as _;
    let mut stdout = std::io::stdout().lock();
    writeln!(stdout, "{line}")?;
    stdout.flush()
}

fn settle<T: Op>(op: &T, out: &T::Out) -> anyhow::Result<()> {
    match op.failure(out) {
        None => Ok(()),
        Some(failure) => Err(CliError::outcome(failure.exit, failure.code, failure.message).into()),
    }
}

/// The CLI's own error goes through an operation and comes back whole.
fn from_cli(error: anyhow::Error) -> OpError {
    let described = crate::cli_contract::describe_failure(&error);
    OpError {
        status: described.status,
        hint: described.hint,
        retryable: described.retryable,
        needs_ability: described
            .needs_ability
            .and_then(|ability| ability.parse().ok()),
        cause: Some(error),
        ..OpError::new(described.code, described.message)
    }
}

/// The ID of the app that `value` names, by ID, name or repository.
pub(crate) async fn app_id(api: &Api, value: &str) -> anyhow::Result<String> {
    let app = oore_ops::app::resolve(api, value).await;
    Ok(app.map_err(into_cli)?.id)
}

/// The app that is named, that of the repository this runs in, or outside a
/// repository the only one there is.
pub(crate) async fn app_or_here(
    api: &Api,
    named: Option<&str>,
) -> anyhow::Result<oore_contract::Project> {
    if let Some(name) = named {
        return oore_ops::app::resolve(api, name).await.map_err(into_cli);
    }
    let unnamed = |message: String| {
        CliError::usage(message).with_hint("Pass --app. `oore app list` shows the apps.")
    };
    let Some(repository) = crate::here::repository() else {
        // A repository that says nothing may well be another app's.
        let only = match crate::here::is_repository() {
            true => None,
            false => oore_ops::app::only(api).await.map_err(into_cli)?,
        };
        return only.ok_or_else(|| unnamed("this folder does not say which app".into()).into());
    };
    let found = oore_ops::app::of_repository(api, repository).await;
    found.map_err(into_cli)?.ok_or_else(|| {
        let message = format!("{repository}, the repository here, is not an app in Oore");
        unnamed(message).into()
    })
}

/// The ID of the pipeline that `value` names, by ID or name.
pub(crate) async fn pipeline_id(
    api: &Api,
    value: &str,
    app: Option<&str>,
) -> anyhow::Result<String> {
    let pipeline = oore_ops::pipeline::resolve(api, value, app).await;
    Ok(pipeline.map_err(into_cli)?.id)
}

pub(crate) fn into_cli(error: OpError) -> anyhow::Error {
    error.cause.unwrap_or_else(|| {
        let exit = match error.code.as_str() {
            "not_found" => exit::NOT_FOUND,
            _ => error.status.map_or(exit::FAILED, exit_for_status),
        };
        let mut cli = CliError::new(exit, error.code, error.message);
        cli.retryable = error.retryable;
        cli.needs_ability = error
            .needs_ability
            .map(|ability| ability.as_str().to_string());
        cli.hint = error.hint.map(|hint| {
            oore_ops::name_operations(&hint, |meta| match meta.command.shell() {
                Some(command) => format!("`{command}`"),
                None => meta.title.to_lowercase(),
            })
        });
        cli.into()
    })
}

impl Api {
    fn request(&self, request: &Request) -> reqwest::RequestBuilder {
        let method = match request.method {
            Method::Get => reqwest::Method::GET,
            Method::Post => reqwest::Method::POST,
            Method::Put => reqwest::Method::PUT,
            Method::Delete => reqwest::Method::DELETE,
        };
        let mut builder = self.client.request(method, self.url(&request.target()));
        if let Some(body) = &request.body {
            builder = builder.json(body);
        }
        if let Some(key) = &request.idempotency_key {
            builder = builder.header("Idempotency-Key", key);
        }
        builder
    }
}

impl oore_ops::Api for Api {
    fn send(&self, request: Request) -> BoxFuture<'_, Result<Value, OpError>> {
        Box::pin(async move {
            Self::send(self, self.request(&request), request.what)
                .await
                .map_err(from_cli)
        })
    }

    fn events(
        &self,
        request: Request,
        last_event: Option<i64>,
    ) -> BoxFuture<'_, Option<Box<dyn Events>>> {
        Box::pin(async move {
            let stream = stream(self, &request, last_event).await.ok()?;
            Some(Box::new(stream) as Box<dyn Events>)
        })
    }
}

/// Opens an event stream, resuming after `last_event` when given.
pub(crate) async fn stream(
    api: &Api,
    request: &Request,
    last_event: Option<i64>,
) -> anyhow::Result<EventStream> {
    let mut builder = api
        .request(request)
        .header(reqwest::header::ACCEPT, "text/event-stream");
    if let Some(last_event) = last_event {
        builder = builder.header("Last-Event-ID", last_event.to_string());
    }
    let response = api.execute(builder).await?;
    if !response.status().is_success() {
        return Err(api_failure(response, request.what).await.into());
    }
    Ok(EventStream {
        response,
        parser: SseParser::default(),
        pending: std::collections::VecDeque::new(),
    })
}

pub(crate) struct EventStream {
    response: reqwest::Response,
    parser: SseParser,
    pending: std::collections::VecDeque<ServerEvent>,
}

impl EventStream {
    /// The next event, or `None` when the stream ends.
    pub(crate) async fn next(&mut self) -> anyhow::Result<Option<ServerEvent>> {
        loop {
            if let Some(event) = self.pending.pop_front() {
                return Ok(Some(event));
            }
            let chunk = self.response.chunk().await;
            let Some(bytes) = chunk.context("the log stream was cut")? else {
                return Ok(None);
            };
            self.pending.extend(self.parser.push(&bytes));
        }
    }
}

impl Events for EventStream {
    fn next(&mut self) -> BoxFuture<'_, Option<ServerEvent>> {
        Box::pin(async move { Self::next(self).await.ok().flatten() })
    }
}

#[cfg(test)]
mod tests {
    use clap::CommandFactory as _;

    use oore_ops::Command;

    /// An operation without a command must say why in its META, and one with
    /// a command must take the same arguments there.
    #[test]
    fn every_operation_has_its_command() {
        let cli = crate::Cli::command();
        for entry in oore_ops::REGISTRY {
            let Command::Is(path) = entry.meta.command else {
                continue;
            };
            let command = path.split(' ').fold(&cli, |command, name| {
                command
                    .find_subcommand(name)
                    .unwrap_or_else(|| panic!("there is no `oore {path}`"))
            });
            let about = command.get_about().map(ToString::to_string);
            assert_eq!(about.as_deref(), Some(entry.meta.about), "{path}");
            for argument in (entry.arguments)() {
                assert!(
                    command.get_arguments().any(|arg| arg.get_id() == &argument),
                    "`oore {path}` does not take {argument}"
                );
            }
        }
    }
}

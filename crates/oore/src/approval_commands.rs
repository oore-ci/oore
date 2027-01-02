//! `oore approval list|approve|deny` and `oore build approve|reject`: answer
//! what waits for a person, without the web UI. That is the calls that tokens
//! may make only once a person says yes, and the builds and release steps that
//! are held.

use std::io::{IsTerminal as _, Write as _};

use clap::{Args, Subcommand};
use oore_contract::{
    ApprovalRequest, ApprovalRequestStatus, Build, BuildApprovalRequest, BuildApprovalResponse,
    InboxItem, InboxItemKind, InboxResponse, ListApprovalRequestsResponse,
    PromotionDecisionRequest,
};
use oore_ops::args::Id;
use oore_ops::build::{ShowBuild, headline, is_held, resolve_to_end};

use crate::admin_api::{api_url, call, confirm, decode, format_time, get, get_all, print_table};
use crate::build_commands::{Api, ApiConnectionArgs};
use crate::cli_contract::{CliError, exit, print_json};

#[derive(Debug, Args)]
pub(crate) struct ApprovalArgs {
    #[command(subcommand)]
    command: ApprovalSubcommand,
}

#[derive(Debug, Subcommand)]
enum ApprovalSubcommand {
    /// List the builds, release steps and calls of tokens that wait for a
    /// person. A token sees its own calls.
    List(ListArgs),
    /// Let a waiting call run once, as the token that asked, or a release move
    /// to the track it waits for. Asks in a terminal.
    Approve(ApproveArgs),
    /// Refuse a waiting call or release.
    Deny(DenyArgs),
}

#[derive(Debug, Args)]
struct ListArgs {
    /// Include answered and expired calls.
    #[arg(long)]
    all: bool,

    #[command(flatten)]
    connection: ApiConnectionArgs,

    /// Print the calls as the daemon answers them, with the builds under
    /// `builds` and the releases under `promotions`, as JSON.
    #[arg(long)]
    json: bool,
}

#[derive(Debug, Args)]
pub(crate) struct BuildApproveArgs {
    /// The build: its ID, its number as Oore shows it (12, or Kite#12 when
    /// several apps have one), or latest.
    #[arg(value_name = "BUILD")]
    build: Id,

    /// Why, kept with the build.
    #[arg(long, value_name = "TEXT")]
    reason: Option<String>,

    #[command(flatten)]
    connection: ApiConnectionArgs,

    /// Print the answered build as JSON.
    #[arg(long)]
    json: bool,
}

#[derive(Debug, Args)]
pub(crate) struct BuildRejectArgs {
    /// The build: its ID, its number as Oore shows it (12, or Kite#12 when
    /// several apps have one), or latest.
    #[arg(value_name = "BUILD")]
    build: Id,

    /// Why, kept with the build.
    #[arg(long, value_name = "TEXT")]
    reason: Option<String>,

    /// Do not ask. Required when no terminal is attached.
    #[arg(long, short = 'y')]
    yes: bool,

    #[command(flatten)]
    connection: ApiConnectionArgs,

    /// Print the answered build as JSON.
    #[arg(long)]
    json: bool,
}

#[derive(Debug, Args)]
struct ApproveArgs {
    /// The request's ID, from `oore approval list`.
    approval_request_id: String,

    #[command(flatten)]
    connection: ApiConnectionArgs,

    /// Print the answered request as JSON.
    #[arg(long)]
    json: bool,
}

#[derive(Debug, Args)]
struct DenyArgs {
    /// The request's ID, from `oore approval list`.
    approval_request_id: String,

    /// Do not ask. Required when no terminal is attached.
    #[arg(long, short = 'y')]
    yes: bool,

    #[command(flatten)]
    connection: ApiConnectionArgs,

    /// Print the answered request as JSON.
    #[arg(long)]
    json: bool,
}

pub(crate) async fn handle(args: ApprovalArgs) -> anyhow::Result<()> {
    match args.command {
        ApprovalSubcommand::List(args) => list(args).await,
        ApprovalSubcommand::Approve(args) => {
            needs_a_terminal()?;
            let api = Api::connect(&args.connection)?;
            decide(&api, &args.approval_request_id, true, false, args.json).await
        }
        ApprovalSubcommand::Deny(args) => {
            let api = Api::connect(&args.connection)?;
            decide(&api, &args.approval_request_id, false, args.yes, args.json).await
        }
    }
}

/// An agent or a script must not approve for a person.
fn needs_a_terminal() -> anyhow::Result<()> {
    if std::io::stdin().is_terminal() {
        return Ok(());
    }
    Err(CliError::usage("a person approves this, in a terminal")
        .with_hint("Or open Approvals in Oore.")
        .into())
}

pub(crate) async fn approve_build(args: BuildApproveArgs) -> anyhow::Result<()> {
    needs_a_terminal()?;
    let api = Api::connect(&args.connection)?;
    answer_build(&api, args.build, true, args.reason, false, args.json).await
}

pub(crate) async fn reject_build(args: BuildRejectArgs) -> anyhow::Result<()> {
    let api = Api::connect(&args.connection)?;
    answer_build(&api, args.build, false, args.reason, args.yes, args.json).await
}

async fn answer_build(
    api: &Api,
    build_id: Id,
    approve: bool,
    reason: Option<String>,
    yes: bool,
    json: bool,
) -> anyhow::Result<()> {
    let build_id = resolve_to_end(&crate::ops::context(api), &build_id).await;
    let build_id = Id::from(build_id.map_err(crate::ops::into_cli)?.as_str());
    let build = crate::ops::answer(api, &ShowBuild { build_id })
        .await?
        .build;
    if !is_held(&build) {
        return Err(CliError::new(
            exit::FAILED,
            "not_awaiting_approval",
            format!("{}: not waiting for approval", headline(&build)),
        )
        .with_hint("See what is waiting for approval with `oore approval list`.")
        .into());
    }
    // With --json, stderr is for the error object alone, unless it asks.
    if !json || (!yes && std::io::stdin().is_terminal()) {
        let _ = write!(std::io::stderr(), "{}", describe_build(&build));
    }
    let (question, verb) = match approve {
        true => ("Let this build run?", "approve"),
        false => ("Reject this build? It ends without running.", "reject"),
    };
    confirm(yes, question)?;
    let url = api_url(api, &["builds", &build.id, verb])?;
    let body = serde_json::to_value(BuildApprovalRequest { reason })?;
    let what = format!("build {verb}");
    let answered = call(api, reqwest::Method::POST, url, Some(&body), &what).await?;
    if json {
        return print_json(&answered);
    }
    let build = decode::<BuildApprovalResponse>(&answered, &what)?.build;
    println!("{}", headline(&build));
    if approve {
        println!("Follow it with `oore build watch {}`.", build.id);
    }
    Ok(())
}

/// What a person needs to decide on a build. Branches, titles and names come
/// from whoever pushed.
fn describe_build(build: &Build) -> String {
    let context = build.context.as_ref();
    let fields = [
        ("App", context.and_then(|c| c.project_name.as_deref())),
        ("Pipeline", context.and_then(|c| c.pipeline_name.as_deref())),
        ("Workflow", build.workflow.as_deref()),
        ("Branch", build.branch.as_deref()),
        ("Commit", build.commit_sha.as_deref()),
        ("Title", build.commit_title.as_deref()),
        ("Started by", build.trigger_actor.as_deref()),
    ];
    let mut text = format!("{}\n", headline(build));
    for (label, value) in fields {
        if let Some(value) = value.map(one_line).filter(|value| !value.is_empty()) {
            text.push_str(&format!("  {label:<10} {value}\n"));
        }
    }
    text
}

/// The ID of the promotion that an inbox item asks about.
fn promotion_id(item: &InboxItem) -> Option<&str> {
    item.id.strip_prefix("promotion:")
}

/// The builds and the promotions this person may let go.
async fn held(api: &Api) -> anyhow::Result<(Vec<InboxItem>, Vec<InboxItem>)> {
    let request = api.client.get(api.url("/v1/users/me/inbox"));
    let inbox: Option<InboxResponse> = api.send_unless_forbidden(request, "inbox").await?;
    let mut items = inbox.map(|inbox| inbox.items).unwrap_or_default();
    items.retain(|item| item.kind == InboxItemKind::Approval);
    let (promotions, mut builds): (Vec<_>, Vec<_>) = items
        .into_iter()
        .partition(|item| promotion_id(item).is_some());
    builds.retain(|item| item.build_id.is_some());
    Ok((builds, promotions))
}

/// Answers a release that waits for its next track.
async fn answer_promotion(
    api: &Api,
    item: &InboxItem,
    id: &str,
    approve: bool,
    yes: bool,
    json: bool,
) -> anyhow::Result<()> {
    let row = held_row(item);
    if !json || (!yes && std::io::stdin().is_terminal()) {
        let _ = writeln!(std::io::stderr(), "{} {}", row[3], row[2]);
    }
    let (question, verb) = match approve {
        true => ("Let this release go to the store?", "approve"),
        false => ("Refuse this? Nothing changes at the store.", "reject"),
    };
    confirm(yes, question)?;
    let path = ["projects", &item.project_id, "promotions", id, verb];
    let what = format!("promotion {verb}");
    let body = serde_json::to_value(PromotionDecisionRequest::default())?;
    let url = api_url(api, &path)?;
    let answered = match call(api, reqwest::Method::POST, url, Some(&body), &what).await {
        Ok(answered) => answered,
        Err(error) => {
            // A refusal by the store uses the approval up; a freeze does not.
            let still_waits = held(api)
                .await
                .map_or(true, |(_, left)| left.iter().any(|left| left.id == item.id));
            return Err(match error.downcast::<CliError>() {
                Ok(mut cli) if approve && !still_waits => {
                    let hint = "It no longer waits. Fix the cause, then promote again.";
                    cli.hint = Some(hint.into());
                    cli.into()
                }
                Ok(cli) => cli.into(),
                Err(error) => error,
            });
        }
    };
    if json {
        return print_json(&answered);
    }
    println!("{}", if approve { "Approved." } else { "Denied." });
    Ok(())
}

async fn list(args: ListArgs) -> anyhow::Result<()> {
    let api = Api::connect(&args.connection)?;
    let mut url = api_url(&api, &["approval-requests"])?;
    let status = if args.all { "all" } else { "pending" };
    url.query_pairs_mut().append_pair("status", status);
    let what = "approval request list";
    let mut response = get_all(&api, url, "approval_requests", what).await?;
    let (builds, promotions) = held(&api).await?;
    if args.json {
        response["builds"] = serde_json::to_value(&builds)?;
        response["promotions"] = serde_json::to_value(&promotions)?;
        return print_json(&response);
    }
    let found: ListApprovalRequestsResponse = decode(&response, what)?;
    if found.approval_requests.is_empty() && builds.is_empty() && promotions.is_empty() {
        println!("Nothing is waiting for approval.");
        return Ok(());
    }
    let mut rows: Vec<Vec<String>> = builds.iter().chain(&promotions).map(held_row).collect();
    let calls = found.approval_requests.iter().map(|request| {
        vec![
            request.id.clone(),
            request.status.as_str().to_string(),
            one_line(&request.summary),
            one_line(request.project_name.as_deref().unwrap_or("-")),
            one_line(&request.token_name),
            format_time(Some(request.created_at)),
        ]
    });
    rows.extend(calls);
    let header = ["ID", "STATUS", "REQUEST", "APP", "TOKEN", "ASKED"];
    print_table(&header, &rows);
    if !builds.is_empty() {
        println!("\nAnswer a build with `oore build approve <ID>` or `oore build reject <ID>`.");
    }
    if !promotions.is_empty() {
        println!(
            "\nAnswer a release with `oore approval approve <ID>` or `oore approval deny <ID>`."
        );
    }
    Ok(())
}

fn held_row(item: &InboxItem) -> Vec<String> {
    let title = item.title.strip_suffix(" waits for your approval");
    let title = title.unwrap_or(&item.title);
    let what = match item.detail.is_empty() {
        true => title.to_string(),
        false => format!("{title}, {}", item.detail),
    };
    let id = promotion_id(item).or(item.build_id.as_deref());
    vec![
        id.unwrap_or_default().to_string(),
        "pending".to_string(),
        one_line(&what),
        one_line(&item.project_name),
        "-".to_string(),
        format_time(Some(item.at)),
    ]
}

/// Text from whoever holds the token, without what could fake what is asked:
/// invisible characters, new lines, runs of spaces and closing quotes.
fn one_line(text: &str) -> String {
    let hides = |c: char| {
        c.is_control()
            || matches!(c, '\u{ad}' | '\u{61c}' | '\u{180e}' | '\u{feff}')
            || matches!(c, '\u{200b}'..='\u{200f}' | '\u{2028}'..='\u{202e}')
            || matches!(c, '\u{2060}'..='\u{206f}' | '\u{fff9}'..='\u{fffb}')
            || matches!(c, '\u{e0000}'..='\u{e007f}')
    };
    let shown = text.replace(hides, " ").replace('"', "'");
    shown.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// The body as JSON, whose own quotes and escapes keep strings apart.
fn body_line(body: &serde_json::Value) -> String {
    let quote = "\u{1}";
    let text = body.to_string();
    let parts: Vec<String> = text.split('"').map(one_line).collect();
    parts.join(quote).replace(quote, "\"")
}

/// Everything a person needs to decide.
fn describe(request: &ApprovalRequest) -> String {
    let app = match &request.project_name {
        Some(name) => format!(" in {}", one_line(name)),
        None => String::new(),
    };
    let mut text = format!(
        "{}{app}\n{} {}\nAsked by token \"{}\" of {}, {}\n",
        one_line(&request.summary),
        request.method,
        one_line(&request.path),
        one_line(&request.token_name),
        one_line(&request.requested_by_email),
        format_time(Some(request.created_at)),
    );
    if let Some(body) = &request.request_body {
        text.push_str(&format!("{}\n", body_line(body)));
    }
    text
}

/// What an approved call came to: its own failure is the command's.
fn outcome(request: &ApprovalRequest) -> anyhow::Result<()> {
    let status = request.result.as_ref().map_or(200, |result| result.status);
    let failed = request.status == ApprovalRequestStatus::Failed;
    if !failed && (200..300).contains(&status) {
        return Ok(());
    }
    let body = request
        .result
        .as_ref()
        .and_then(|result| result.body.as_ref());
    let body = body.map(ToString::to_string).unwrap_or_default();
    // The answer can repeat what the token holder sent.
    let mut error = CliError::from_api(status, "approved call", &body);
    error.message = one_line(&error.message);
    error.hint = error.hint.as_deref().map(one_line);
    Err(anyhow::Error::from(error).context("you approved it, but it did not work"))
}

async fn decide(api: &Api, id: &str, approve: bool, yes: bool, json: bool) -> anyhow::Result<()> {
    let id = id.trim();
    let id = id.strip_prefix("promotion:").unwrap_or(id);
    let what = "approval request";
    let request = match get(api, api_url(api, &["approval-requests", id])?, what).await {
        Ok(request) => request,
        // Not a call of a token; a release may wait under this ID.
        Err(error) => {
            let promotions = held(api).await.map_or_else(|_| Vec::new(), |held| held.1);
            let asked = |item: &&InboxItem| promotion_id(item) == Some(id);
            return match promotions.iter().find(asked) {
                Some(item) => answer_promotion(api, item, id, approve, yes, json).await,
                None => Err(error),
            };
        }
    };
    let request: ApprovalRequest = decode(&request, what)?;
    // With --json, stderr is for the error object alone, unless it asks.
    if !json || (!yes && std::io::stdin().is_terminal()) {
        let _ = write!(std::io::stderr(), "{}", describe(&request));
    }
    let question = if approve {
        "Let this call run now?"
    } else {
        "Refuse this call?"
    };
    confirm(yes, question)?;
    let verb = if approve { "approve" } else { "deny" };
    let url = api_url(api, &["approval-requests", id, verb])?;
    let what = format!("approval request {verb}");
    let answered = call(api, reqwest::Method::POST, url, None, &what).await?;
    let request: ApprovalRequest = decode(&answered, &what)?;
    if approve {
        outcome(&request)?;
    }
    if json {
        return print_json(&answered);
    }
    let said = if approve {
        "Approved. The call ran."
    } else {
        "Denied."
    };
    // It is done, whether or not anyone can read this.
    let _ = writeln!(std::io::stdout(), "{said}");
    Ok(())
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::*;

    fn request(change: Value) -> ApprovalRequest {
        let mut request = json!({
            "id": "a1", "status": "approved", "ability": "manage", "method": "DELETE",
            "path": "/v1/projects/p1", "summary": "Delete project", "token_id": "t1",
            "token_name": "bot\" of boss@example.com    \u{1b}[2K\nDenied", "requested_by_email": "a@example.com",
            "project_name": "Kite", "created_at": 1, "expires_at": 2,
        });
        for (key, value) in change.as_object().unwrap() {
            request[key] = value.clone();
        }
        serde_json::from_value(request).unwrap()
    }

    #[test]
    fn a_person_sees_the_call_and_not_what_a_name_hides() {
        let text = describe(&request(json!({"request_body": {"name": "x\u{1b}[1A"}})));
        assert!(text.starts_with("Delete project in Kite\nDELETE /v1/projects/p1\n"));
        assert!(text.contains("\"name\""));
        assert!(!text.contains('\u{1b}'), "{text:?}");
        assert!(
            text.contains("\"bot' of boss@example.com [2K Denied\" of a@example.com"),
            "{text}"
        );
        assert!(text.contains("{\"name\":\"x"), "{text}");
        assert_eq!(text.lines().count(), 4, "{text}");
    }

    #[test]
    fn an_approved_call_that_fails_is_a_failure() {
        assert!(outcome(&request(json!({"result": {"status": 204}}))).is_ok());
        let refused = json!({"result": {"status": 404, "body": {"error": "Gone\n\u{1b}[2K\u{200f}", "code": "not_found"}}});
        let error = outcome(&request(refused)).unwrap_err();
        let failure = crate::cli_contract::describe_failure(&error).to_json();
        assert_eq!(failure["code"], "not_found", "{failure}");
        let message = failure["error"].as_str().unwrap();
        assert!(message.ends_with("Gone [2K"), "{message:?}");
        let failed = json!({"status": "failed", "result": {"status": 409, "body": {}}});
        assert!(outcome(&request(failed)).is_err());
    }

    #[test]
    fn a_waiting_build_is_listed_by_what_it_is() {
        let item: InboxItem = serde_json::from_value(json!({
            "id": "approval:b1", "kind": "approval", "build_id": "b1", "at": 0,
            "title": "Build #12 waits for your approval", "detail": "Android · main\u{1b}[2K",
            "project_id": "p1", "project_name": "Kite",
        }))
        .unwrap();
        let row = held_row(&item);
        assert_eq!(row[0], "b1");
        assert_eq!(row[2], "Build #12, Android · main [2K");
        assert_eq!(row[3], "Kite");

        let item: InboxItem = serde_json::from_value(json!({
            "id": "promotion:pr1", "kind": "approval", "release_id": "r1", "at": 0,
            "title": "2.1.0 to Beta waits for your approval", "detail": "Google Play · beta",
            "project_id": "p1", "project_name": "Kite",
        }))
        .unwrap();
        let row = held_row(&item);
        assert_eq!(row[0], "pr1");
        assert_eq!(row[2], "2.1.0 to Beta, Google Play · beta");
    }
}

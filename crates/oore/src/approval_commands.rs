//! `oore approval list|approve|deny`: answer the calls that tokens may make
//! only once a person says yes, without the web UI.

use std::io::{IsTerminal as _, Write as _};

use clap::{Args, Subcommand};
use oore_contract::{ApprovalRequest, ApprovalRequestStatus, ListApprovalRequestsResponse};

use crate::admin_api::{api_url, call, confirm, decode, format_time, get, get_all, print_table};
use crate::build_commands::{Api, ApiConnectionArgs};
use crate::cli_contract::{CliError, print_json};

#[derive(Debug, Args)]
pub(crate) struct ApprovalArgs {
    #[command(subcommand)]
    command: ApprovalSubcommand,
}

#[derive(Debug, Subcommand)]
enum ApprovalSubcommand {
    /// List the calls that wait for a person. A token sees its own.
    List(ListArgs),
    /// Let a waiting call run once, as the token that asked. Asks in a
    /// terminal, so a script or an agent cannot answer for you.
    Approve(ApproveArgs),
    /// Refuse a waiting call.
    Deny(DenyArgs),
}

#[derive(Debug, Args)]
struct ListArgs {
    /// Include answered and expired requests.
    #[arg(long)]
    all: bool,

    #[command(flatten)]
    connection: ApiConnectionArgs,

    /// Print the daemon's response as JSON.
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
            if !std::io::stdin().is_terminal() {
                return Err(CliError::usage("a person approves this, in a terminal")
                    .with_hint("Or open Approvals in Oore.")
                    .into());
            }
            let api = Api::connect(&args.connection)?;
            decide(&api, &args.approval_request_id, true, false, args.json).await
        }
        ApprovalSubcommand::Deny(args) => {
            let api = Api::connect(&args.connection)?;
            decide(&api, &args.approval_request_id, false, args.yes, args.json).await
        }
    }
}

async fn list(args: ListArgs) -> anyhow::Result<()> {
    let api = Api::connect(&args.connection)?;
    let mut url = api_url(&api, &["approval-requests"])?;
    let status = if args.all { "all" } else { "pending" };
    url.query_pairs_mut().append_pair("status", status);
    let what = "approval request list";
    let response = get_all(&api, url, "approval_requests", what).await?;
    if args.json {
        return print_json(&response);
    }
    let found: ListApprovalRequestsResponse = decode(&response, what)?;
    if found.approval_requests.is_empty() {
        println!("Nothing waits for approval.");
        return Ok(());
    }
    let rows: Vec<Vec<String>> = found
        .approval_requests
        .iter()
        .map(|request| {
            vec![
                request.id.clone(),
                request.status.as_str().to_string(),
                one_line(&request.summary),
                one_line(request.project_name.as_deref().unwrap_or("-")),
                one_line(&request.token_name),
                format_time(Some(request.created_at)),
            ]
        })
        .collect();
    let header = ["ID", "STATUS", "CALL", "APP", "TOKEN", "ASKED"];
    print_table(&header, &rows);
    Ok(())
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
    let what = "approval request";
    let request = get(api, api_url(api, &["approval-requests", id])?, what).await?;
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
}

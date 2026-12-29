//! Shared plumbing for the admin command families (`oore token`, `secret`,
//! `signing`, `tester`, `runner list`, `release`, `promote`): JSON calls to
//! the daemon, errors that keep the HTTP status, reading secret values
//! without putting them in arguments, and asking before destructive writes.

use std::io::{IsTerminal, Read};
use std::path::Path;

use anyhow::Context;
use serde_json::Value;

use crate::build_commands::Api;
use crate::cli_contract::CliError;

/// Adds a hint to a 403 naming what the caller needs.
pub(crate) fn with_forbidden_hint(error: anyhow::Error, hint: &str) -> anyhow::Error {
    match error.downcast::<CliError>() {
        Ok(cli) if cli.status == Some(403) => cli.with_hint(hint).into(),
        Ok(cli) => cli.into(),
        Err(error) => error,
    }
}

/// `<daemon>/v1/<segments...>` with each segment escaped.
pub(crate) fn api_url(api: &Api, segments: &[&str]) -> anyhow::Result<url::Url> {
    let mut path = vec!["v1"];
    path.extend(segments.iter().map(|segment| segment.trim()));
    Ok(url::Url::parse(&api.url_with(&path)?)?)
}

/// One call to the daemon. Answers `Value::Null` for an empty body.
pub(crate) async fn call(
    api: &Api,
    method: reqwest::Method,
    url: url::Url,
    body: Option<&Value>,
    what: &str,
) -> anyhow::Result<Value> {
    let mut request = api
        .client
        .request(method.clone(), url)
        .bearer_auth(api.token());
    if let Some(body) = body {
        request = request.json(body);
    }
    let response = request
        .send()
        .await
        .with_context(|| format!("failed to reach daemon at {}", api.daemon_url))?;
    let mut status = response.status();
    let mut text = response
        .text()
        .await
        .with_context(|| format!("failed to read the {what} response"))?;
    // A token set to "ask a person first" gets 202 and an approval request.
    if let Some(approval) = crate::approval_wait::pending_approval(status.as_u16(), &text) {
        let (answer_status, answer) = crate::approval_wait::settle(api, approval).await?;
        status = reqwest::StatusCode::from_u16(answer_status).unwrap_or(status);
        text = answer;
    }
    if status.is_success() {
        if text.trim().is_empty() {
            return Ok(Value::Null);
        }
        return serde_json::from_str(&text)
            .with_context(|| format!("failed to parse the {what} response"));
    }
    Err(CliError::from_api(status.as_u16(), what, &text).into())
}

pub(crate) async fn get(api: &Api, url: url::Url, what: &str) -> anyhow::Result<Value> {
    call(api, reqwest::Method::GET, url, None, what).await
}

/// Reads every page of a list endpoint into the first page's answer.
pub(crate) async fn get_all(
    api: &Api,
    url: url::Url,
    list: &str,
    what: &str,
) -> anyhow::Result<Value> {
    let mut all: Option<Value> = None;
    let mut read = 0;
    loop {
        let mut page_url = url.clone();
        page_url
            .query_pairs_mut()
            .append_pair("limit", "100")
            .append_pair("offset", &read.to_string());
        let page = get(api, page_url, what).await?;
        let items = page[list].as_array().cloned().unwrap_or_default();
        let total = page["total"].as_u64().unwrap_or(0);
        read += items.len();
        let done = items.is_empty() || read as u64 >= total;
        let merged = match all.take() {
            None => page,
            Some(mut merged) => {
                if let Some(rows) = merged[list].as_array_mut() {
                    rows.extend(items);
                }
                merged
            }
        };
        if done {
            return Ok(merged);
        }
        all = Some(merged);
    }
}

/// Decodes a response for the human output, keeping `--json` output as the
/// daemon sent it.
pub(crate) fn decode<T: serde::de::DeserializeOwned>(
    value: &Value,
    what: &str,
) -> anyhow::Result<T> {
    serde_json::from_value(value.clone()).with_context(|| format!("unexpected {what} response"))
}

pub(crate) use crate::cli_contract::print_json;

/// `2026-11-16 20:44 UTC`, or `-` for none.
pub(crate) fn format_time(unix: Option<i64>) -> String {
    unix.map_or_else(|| "-".to_string(), oore_ops::text::time)
}

/// Prints rows as aligned columns under a header.
pub(crate) fn print_table(header: &[&str], rows: &[Vec<String>]) {
    print!("{}", oore_ops::text::render_table(header, rows));
}

/// Where a secret value comes from. Never from a command-line argument, so
/// it stays out of shell history and process lists.
#[derive(Debug, Clone, Copy)]
pub(crate) enum SecretSource<'a> {
    /// A file's contents.
    File(&'a Path),
    /// An environment variable's value.
    Env(&'a str),
    /// Standard input: a hidden prompt in a terminal, else everything piped
    /// in.
    Stdin,
}

pub(crate) fn read_secret(source: SecretSource<'_>, prompt: &str) -> anyhow::Result<String> {
    let value = match source {
        SecretSource::File(path) => std::fs::read_to_string(path)
            .with_context(|| format!("failed to read {}", path.display()))?,
        SecretSource::Env(name) => std::env::var(name)
            .with_context(|| format!("environment variable {name} is not set"))?,
        SecretSource::Stdin => {
            if std::io::stdin().is_terminal() {
                let terminal = oore_cli_ui::Terminal::new(oore_cli_ui::ColorMode::Auto);
                match terminal.password(prompt, false)? {
                    oore_cli_ui::PromptResult::Submitted(value) => value,
                    oore_cli_ui::PromptResult::Cancelled => anyhow::bail!("cancelled"),
                }
            } else {
                let mut value = String::new();
                std::io::stdin()
                    .read_to_string(&mut value)
                    .context("failed to read standard input")?;
                value
            }
        }
    };
    // A trailing newline from `echo` or a file editor is never part of it.
    let value = value
        .strip_suffix("\r\n")
        .or_else(|| value.strip_suffix('\n'))
        .unwrap_or(&value)
        .to_string();
    anyhow::ensure!(!value.is_empty(), "the value is empty");
    Ok(value)
}

/// Asks before a destructive write. Without a terminal, `--yes` is required
/// so a script never blocks on a prompt.
pub(crate) fn confirm(yes: bool, question: &str) -> anyhow::Result<()> {
    if yes {
        return Ok(());
    }
    if !std::io::stdin().is_terminal() {
        return Err(CliError::usage(format!(
            "{question} Pass --yes to confirm when no terminal is attached."
        ))
        .into());
    }
    let terminal = oore_cli_ui::Terminal::new(oore_cli_ui::ColorMode::Auto);
    match terminal.confirm(question, false)? {
        oore_cli_ui::PromptResult::Submitted(true) => Ok(()),
        _ => anyhow::bail!("cancelled"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hint_after(status: u16) -> Option<String> {
        let error = CliError::from_api(status, "x", "").into();
        with_forbidden_hint(error, "needs release_manage")
            .downcast::<CliError>()
            .unwrap()
            .hint
    }

    #[test]
    fn a_forbidden_hint_only_lands_on_403() {
        assert_eq!(hint_after(403).as_deref(), Some("needs release_manage"));
        assert_ne!(hint_after(404).as_deref(), Some("needs release_manage"));
    }

    #[test]
    fn a_secret_file_loses_only_its_trailing_newline() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("value");
        std::fs::write(&path, "  s3cret \n").unwrap();
        assert_eq!(
            read_secret(SecretSource::File(&path), "").unwrap(),
            "  s3cret "
        );
        std::fs::write(&path, "\n").unwrap();
        assert!(read_secret(SecretSource::File(&path), "").is_err());
    }
}

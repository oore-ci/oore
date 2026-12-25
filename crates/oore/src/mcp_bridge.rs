//! `oore mcp`: a stdio bridge to the daemon's MCP endpoint, for agent
//! clients that can only start a local command. Each JSON-RPC message read
//! from standard input is posted to `<daemon>/mcp` with the CLI's sign-in,
//! and every answer is written to standard output, one per line. Nothing
//! else goes to standard output; diagnostics go to standard error.
//!
//! The bridge knows nothing about the tools themselves, so the daemon alone
//! decides what an agent can do. It keeps the two transports' rules: it adds
//! the headers Streamable HTTP needs, answers requests side by side, and
//! turns `notifications/cancelled` into a closed HTTP request.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use anyhow::Context;
use base64::Engine;
use clap::Args;
use reqwest::StatusCode;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::task::{AbortHandle, Id, JoinSet};
use tokio::time::Instant;

use crate::build_commands::{Api, ApiConnectionArgs};

const MCP_OFF: &str = "MCP is turned off on this Oore instance. An owner turns it on in Settings > General > MCP, then agents can connect.";

/// How long answers already on their way may take once standard input ends.
/// Debug builds wait less, for the tests in `tests/mcp_bridge.rs`.
const DRAIN: Duration = Duration::from_secs(if cfg!(debug_assertions) { 1 } else { 5 });

const PARSE_ERROR: i64 = -32700;
const INVALID_REQUEST: i64 = -32600;
const INVALID_PARAMS: i64 = -32602;
const INTERNAL_ERROR: i64 = -32603;

#[derive(Debug, Args)]
pub(crate) struct McpArgs {
    /// Offer only tools marked read-only, and refuse calls to any other.
    #[arg(long, default_value = "false")]
    read_only: bool,

    #[command(flatten)]
    connection: ApiConnectionArgs,
}

struct Bridge {
    api: Api,
    endpoint: url::Url,
    tools: ToolFilter,
    /// The revision `initialize` settled on, for clients older than
    /// 2026-07-28. Newer ones name it in every request.
    legacy_version: Mutex<Option<String>>,
}

/// What `--read-only` needs to know about tools.
struct ToolFilter {
    read_only: bool,
    /// Read-only tool names from the tool lists seen so far.
    names: Mutex<HashSet<String>>,
}

/// Requests whose answer is still wanted, by the task that fetches it.
type Running = HashMap<Id, (Option<Value>, AbortHandle)>;

pub(crate) async fn handle(args: McpArgs) -> anyhow::Result<()> {
    let api = Api::connect(&args.connection)?;
    let mut endpoint = url::Url::parse(&api.daemon_url).context("invalid daemon URL")?;
    endpoint
        .path_segments_mut()
        .map_err(|()| anyhow::anyhow!("invalid daemon URL"))?
        .pop_if_empty()
        .push("mcp");
    let bridge = Arc::new(Bridge {
        api,
        endpoint,
        tools: ToolFilter {
            read_only: args.read_only,
            names: Mutex::default(),
        },
        legacy_version: Mutex::default(),
    });

    let mut lines = BufReader::new(tokio::io::stdin()).lines();
    let mut stdout = tokio::io::stdout();
    let mut tasks = JoinSet::new();
    let mut running = Running::new();
    // Set once standard input ends.
    let mut drain_until = None;
    loop {
        tokio::select! {
            line = lines.next_line(), if drain_until.is_none() => {
                let Some(line) = line.context("failed to read standard input")? else {
                    drain_until = Some(Instant::now() + DRAIN);
                    continue;
                };
                if line.trim().is_empty() {
                    continue;
                }
                let message = match parse_message(&line) {
                    Ok(message) => message,
                    Err(error) => {
                        write_message(&mut stdout, &error).await?;
                        continue;
                    }
                };
                match message.get("method").and_then(Value::as_str) {
                    Some("notifications/cancelled") => {
                        cancel(&mut running, message.pointer("/params/requestId"));
                    }
                    // What follows depends on the revision it settles on.
                    Some("initialize") => {
                        for answer in bridge.answer(message).await {
                            write_message(&mut stdout, &answer).await?;
                        }
                    }
                    _ => {
                        let id = request_id(&message);
                        let bridge = Arc::clone(&bridge);
                        let task = tasks.spawn(async move { bridge.answer(message).await });
                        running.insert(task.id(), (id, task));
                    }
                }
            }
            Some(done) = tasks.join_next_with_id(), if !tasks.is_empty() => {
                match done {
                    // A cancelled request may have finished already; its
                    // answer is no longer wanted.
                    Ok((task, answers)) => if running.remove(&task).is_some() {
                        for answer in answers {
                            write_message(&mut stdout, &answer).await?;
                        }
                    },
                    Err(error) => if let Some((Some(id), _)) = running.remove(&error.id()) {
                        write_message(&mut stdout, &rpc_error(Some(id), INTERNAL_ERROR, "the request failed")).await?;
                    },
                }
            }
            () = tokio::time::sleep_until(drain_until.unwrap_or_else(Instant::now)), if drain_until.is_some() && !tasks.is_empty() => {
                return Ok(());
            }
            else => return Ok(()),
        }
    }
}

/// Stops the request with this ID. Dropping its HTTP request is how
/// Streamable HTTP tells the daemon.
fn cancel(running: &mut Running, id: Option<&Value>) {
    let Some(id) = id else { return };
    running.retain(|_, (running_id, task)| {
        let cancelled = running_id.as_ref() == Some(id);
        if cancelled {
            task.abort();
        }
        !cancelled
    });
}

/// One line of standard input, or the error to answer it with.
fn parse_message(line: &str) -> Result<Value, Value> {
    match serde_json::from_str::<Value>(line) {
        Ok(message) if message.is_object() => Ok(message),
        Ok(_) => Err(rpc_error(
            None,
            INVALID_REQUEST,
            "a message is one JSON object; batches are not supported",
        )),
        Err(error) => Err(rpc_error(
            None,
            PARSE_ERROR,
            &format!("parse error: {error}"),
        )),
    }
}

async fn write_message(stdout: &mut tokio::io::Stdout, message: &Value) -> anyhow::Result<()> {
    let mut line = serde_json::to_string(message)?;
    line.push('\n');
    stdout.write_all(line.as_bytes()).await?;
    stdout.flush().await?;
    Ok(())
}

/// An error response. `id` is left out when the request's could not be read.
fn rpc_error(id: Option<Value>, code: i64, message: &str) -> Value {
    let mut error = json!({ "jsonrpc": "2.0", "error": { "code": code, "message": message } });
    if let Some(id) = id {
        error["id"] = id;
    }
    error
}

/// The `id` of a request, or `None` for a notification.
fn request_id(message: &Value) -> Option<Value> {
    message.get("id").filter(|id| !id.is_null()).cloned()
}

/// The revision a 2026-07-28 or later client names in the request itself.
fn modern_version(message: &Value) -> Option<&str> {
    message
        .pointer("/params/_meta/io.modelcontextprotocol~1protocolVersion")
        .and_then(Value::as_str)
}

/// The standard headers for `message`, which repeat parts of its body.
fn standard_headers(message: &Value, legacy_version: Option<&str>) -> Vec<(&'static str, String)> {
    let Some(version) = modern_version(message) else {
        return legacy_version
            .map(|version| ("MCP-Protocol-Version", header_value(version)))
            .into_iter()
            .collect();
    };
    let mut headers = vec![("MCP-Protocol-Version", header_value(version))];
    let method = message
        .get("method")
        .and_then(Value::as_str)
        .unwrap_or_default();
    headers.push(("Mcp-Method", header_value(method)));
    let name = match method {
        "tools/call" | "prompts/get" => message.pointer("/params/name"),
        "resources/read" => message.pointer("/params/uri"),
        _ => None,
    };
    if let Some(name) = name.and_then(Value::as_str) {
        headers.push(("Mcp-Name", header_value(name)));
    }
    headers
}

/// `value` as a header value: unchanged when it is plain ASCII, else in the
/// spec's `=?base64?...?=` form.
fn header_value(value: &str) -> String {
    let plain = value.bytes().all(|byte| (b' '..=b'~').contains(&byte))
        && value.trim() == value
        && !(value.starts_with("=?base64?") && value.ends_with("?="));
    if plain {
        value.to_string()
    } else {
        let encoded = base64::engine::general_purpose::STANDARD.encode(value);
        format!("=?base64?{encoded}?=")
    }
}

impl Bridge {
    /// The messages to write for one message. A failure is an answer too, so
    /// one bad request or a daemon restart does not end the bridge.
    async fn answer(&self, message: Value) -> Vec<Value> {
        match self.forward(&message).await {
            Ok(messages) => messages,
            Err(error) => {
                eprintln!("{}", error.message);
                request_id(&message)
                    .map(|id| rpc_error(Some(id), error.code, &error.message))
                    .into_iter()
                    .collect()
            }
        }
    }

    async fn forward(&self, message: &Value) -> Result<Vec<Value>, Failure> {
        let method = message.get("method").and_then(Value::as_str);
        if self.tools.read_only && method == Some("tools/call") {
            let tool = message
                .pointer("/params/name")
                .and_then(Value::as_str)
                .unwrap_or_default();
            if !self.tool_is_read_only(tool, message).await? {
                return Err(Failure {
                    code: INVALID_PARAMS,
                    message: format!(
                        "{tool} is not a read-only tool, and this bridge runs with --read-only"
                    ),
                });
            }
        }
        let mut messages = self.post(message).await?;
        match method {
            Some("tools/list") => {
                for message in &mut messages {
                    self.tools.filter(message);
                }
            }
            Some("initialize") => {
                if let Some(version) = messages
                    .iter()
                    .find_map(|message| message.pointer("/result/protocolVersion"))
                    .and_then(Value::as_str)
                {
                    *lock(&self.legacy_version) = Some(version.to_string());
                }
            }
            _ => {}
        }
        Ok(messages)
    }

    async fn post(&self, message: &Value) -> Result<Vec<Value>, Failure> {
        let mut request = self
            .api
            .client
            .post(self.endpoint.clone())
            .bearer_auth(self.api.token())
            .header(
                reqwest::header::ACCEPT,
                "application/json, text/event-stream",
            )
            .json(message);
        let legacy_version = lock(&self.legacy_version).clone();
        for (name, value) in standard_headers(message, legacy_version.as_deref()) {
            request = request.header(name, value);
        }
        let response = request.send().await.map_err(|error| {
            Failure::internal(format!(
                "failed to reach daemon at {}: {error}",
                self.api.daemon_url
            ))
        })?;
        let status = response.status();
        let event_stream = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .is_some_and(|value| value.starts_with("text/event-stream"));
        let body = response.text().await.map_err(|error| {
            Failure::internal(format!("failed to read the MCP response: {error}"))
        })?;
        let messages = if event_stream {
            parse_event_stream(&body)
        } else {
            parse_json_body(&body)
        };
        if !messages.is_empty() || (status.is_success() && body.trim().is_empty()) {
            // Empty is a 202: the message was a notification.
            return Ok(messages);
        }
        Err(Failure::internal(match status {
            // An unknown method is a 404 too, but with a JSON-RPC body.
            StatusCode::NOT_FOUND => MCP_OFF.to_string(),
            StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => format!(
                "the daemon refused the MCP request (HTTP {}): sign in with `oore login`, or pass --token or OORE_TOKEN",
                status.as_u16()
            ),
            _ => format!(
                "the daemon answered HTTP {}: {}",
                status.as_u16(),
                body.trim()
            ),
        }))
    }

    /// Whether `tool` is marked read-only, listing the tools when it is not
    /// known yet. `call` is the client's request, whose `_meta` the list needs.
    async fn tool_is_read_only(&self, tool: &str, call: &Value) -> Result<bool, Failure> {
        if !self.tools.knows(tool) {
            let mut list = json!({
                "jsonrpc": "2.0", "id": "oore-mcp-read-only", "method": "tools/list", "params": {},
            });
            if let Some(meta) = call.pointer("/params/_meta") {
                list["params"]["_meta"] = meta.clone();
            }
            for mut message in self.post(&list).await? {
                self.tools.filter(&mut message);
            }
        }
        Ok(self.tools.knows(tool))
    }
}

/// Why a message got no answer from the daemon's MCP endpoint.
struct Failure {
    code: i64,
    message: String,
}

impl Failure {
    fn internal(message: String) -> Self {
        Self {
            code: INTERNAL_ERROR,
            message,
        }
    }
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl ToolFilter {
    fn knows(&self, tool: &str) -> bool {
        lock(&self.names).contains(tool)
    }

    /// Remembers the read-only tools, and with `--read-only` drops the
    /// others from the list.
    fn filter(&self, message: &mut Value) {
        let Some(tools) = message
            .pointer_mut("/result/tools")
            .and_then(Value::as_array_mut)
        else {
            return;
        };
        let read_only = |tool: &Value| {
            tool.pointer("/annotations/readOnlyHint")
                .and_then(Value::as_bool)
                .unwrap_or(false)
        };
        lock(&self.names).extend(
            tools
                .iter()
                .filter(|tool| read_only(tool))
                .filter_map(|tool| tool.get("name")?.as_str().map(str::to_string)),
        );
        if self.read_only {
            tools.retain(read_only);
        }
    }
}

/// The JSON-RPC messages in a JSON body. The API's own errors, such as a
/// 401, are JSON too but not JSON-RPC.
fn parse_json_body(body: &str) -> Vec<Value> {
    match serde_json::from_str::<Value>(body) {
        Ok(Value::Array(batch)) => batch,
        Ok(message) if message.get("jsonrpc").is_some() => vec![message],
        _ => Vec::new(),
    }
}

/// The JSON messages in a `text/event-stream` body: each event's `data`
/// lines joined.
fn parse_event_stream(body: &str) -> Vec<Value> {
    let mut messages = Vec::new();
    let mut data = String::new();
    let flush = |data: &mut String, messages: &mut Vec<Value>| {
        if !data.is_empty() {
            messages.extend(parse_json_body(data));
            data.clear();
        }
    };
    for line in body.lines() {
        if line.is_empty() {
            flush(&mut data, &mut messages);
        } else if let Some(value) = line.strip_prefix("data:") {
            if !data.is_empty() {
                data.push('\n');
            }
            data.push_str(value.strip_prefix(' ').unwrap_or(value));
        }
    }
    flush(&mut data, &mut messages);
    messages
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn event_streams_yield_each_message() {
        let body = "event: message\ndata: {\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{}}\n\n: ping\n\ndata: {\"jsonrpc\":\"2.0\",\ndata: \"method\":\"notifications/progress\"}\n";
        let messages = parse_event_stream(body);
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0]["id"], 1);
        assert_eq!(messages[1]["method"], "notifications/progress");
    }

    fn filter(read_only: bool) -> ToolFilter {
        ToolFilter {
            read_only,
            names: Mutex::default(),
        }
    }

    #[test]
    fn read_only_hides_tools_that_change_things() {
        let list = json!({ "jsonrpc": "2.0", "id": 1, "result": { "tools": [
            { "name": "get_build", "annotations": { "readOnlyHint": true } },
            { "name": "run_build", "annotations": { "readOnlyHint": false } },
            { "name": "cancel_build" }
        ]}});
        let mut open = list.clone();
        filter(false).filter(&mut open);
        assert_eq!(open, list);

        let locked = filter(true);
        let mut filtered = list;
        locked.filter(&mut filtered);
        let tools = filtered["result"]["tools"].as_array().unwrap();
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0]["name"], "get_build");
        assert!(locked.knows("get_build"));
        assert!(!locked.knows("run_build"));
    }

    #[test]
    fn unsafe_header_values_are_encoded_as_the_spec_shows() {
        assert_eq!(header_value("us-west1"), "us-west1");
        assert_eq!(
            header_value("Hello, 世界"),
            "=?base64?SGVsbG8sIOS4lueVjA==?="
        );
        assert_eq!(header_value(" padded "), "=?base64?IHBhZGRlZCA=?=");
        assert_eq!(header_value("line1\nline2"), "=?base64?bGluZTEKbGluZTI=?=");
        assert_eq!(
            header_value("=?base64?literal?="),
            "=?base64?PT9iYXNlNjQ/bGl0ZXJhbD89?="
        );
    }
}

//! The tools that are not operations of `oore-ops`: `find` and `read_guide`
//! say what there is, `read_data` and `change_data` reach what has no tool of
//! its own.
//!
//! All work from the API contract and the labels in [`super::exposure`], so
//! an operation becomes reachable by labelling it. `oore find`, `oore docs`
//! and `oore api` are the commands that do the same.

use std::sync::{Arc, LazyLock};

use axum::http::Method;
use oore_contract::TokenAbility as Ability;
use oore_ops::contract::{self, Operation};
use oore_ops::names;
use rmcp::model::{Tool, ToolAnnotations};
use serde_json::{Map, Value, json};

use super::answer::ToolError;
use super::arguments;
use super::client::ApiClient;
use super::exposure::{self, Exposure};
use super::find::{self, Allowed};
use super::ops::context;

/// How much of an answer one call returns, in bytes of JSON. About 10,000
/// tokens.
const MAX_ANSWER: usize = 40_000;

pub const CHANGE_NEEDS: &str = "a token with the manage or release_manage ability";

const CHANGE: &str = "change_data";

/// Whether the tool changes something, so only some callers see it.
pub fn is_change(tool: &Tool) -> bool {
    tool.name == CHANGE
}

pub static TOOLS: LazyLock<[Tool; 4]> = LazyLock::new(|| {
    let input = |properties: Value, required: Value| {
        object(json!({
            "type": "object",
            "properties": properties,
            "required": required,
            "additionalProperties": false,
        }))
    };
    let parameters = json!({"type": "object", "additionalProperties": true, "description": "Its path and query parameters by name."});
    let tool = |name, title, about, input| {
        Tool::new(name, about, input)
            .with_title(title)
            .with_annotations(ToolAnnotations::new().read_only(true).open_world(false))
    };
    [
        tool(
            "find",
            "Find what Oore can do",
            "Finds what does a job, in plain words: tools, everything else that can be read or \
             changed, and short guides such as how to sign an app or connect a store. Call it \
             before saying that Oore cannot do something. An exact name gives every field.",
            input(
                json!({
                    "question": {"type": "string", "description": "What you want to do or know, such as \"build success rate\" or \"add an app\"."},
                    "limit": {"type": "integer", "minimum": 1, "maximum": 20, "default": 5},
                }),
                json!(["question"]),
            ),
        )
        .with_raw_output_schema(object(json!({
            "type": "object",
            "properties": {
                "found": {"type": "array", "items": {"type": "object"}},
                "next": {"type": "string"},
            },
            "required": ["found"],
        }))),
        tool(
            "read_guide",
            "Read a guide",
            "Reads one short guide that find returned.",
            input(
                json!({"topic": {"type": "string", "description": "Guide topic name returned by find."}}),
                json!(["topic"]),
            ),
        ),
        // What it answers depends on the operation, so no schema fits.
        tool(
            "read_data",
            "Read other data",
            "Reads one operation that find returned. Changes nothing.",
            input(
                json!({
                    "operation": {"type": "string", "description": "Operation name returned by find."},
                    "parameters": parameters,
                    "path": {"type": "string", "description": "Only this part of the answer, such as build.config_snapshot or entries.0."},
                }),
                json!(["operation"]),
            ),
        ),
        tool(
            CHANGE,
            "Change something else",
            "Runs one operation that find returned for change_data: add an app or pipeline, \
             connect a store with a saved key, freeze releases, and more. Do it only when the \
             person asked for that change.",
            input(
                json!({
                    "operation": {"type": "string", "description": "Operation name returned by find."},
                    "parameters": parameters,
                    "body": {"type": "object", "additionalProperties": true, "description": "The fields to send. find with the operation's name lists them."},
                    "dry_run": {"type": "boolean", "description": "Only check the arguments and show the request."},
                    "idempotency_key": {"type": "string", "description": "Your own ID for this change, so a retry does it once. For operations that say takes_idempotency_key."},
                }),
                json!(["operation"]),
            ),
        )
        .with_annotations(
            ToolAnnotations::new()
                .read_only(false)
                .destructive(true)
                .open_world(false),
        ),
    ]
});

fn object(schema: Value) -> Arc<Map<String, Value>> {
    match schema {
        Value::Object(map) => Arc::new(map),
        _ => Arc::default(),
    }
}

pub fn tool(name: &str) -> Option<&'static Tool> {
    TOOLS.iter().find(|tool| tool.name == name)
}

/// The ability a caller without any for `change_data` needs for the change
/// they asked for. `None` when no ability opens it: the call itself then
/// says where to go instead.
pub fn change_ability(arguments: Option<&Map<String, Value>>) -> Option<Ability> {
    let id = arguments.and_then(|arguments| arguments.get("operation")?.as_str());
    let (operation, _) = operation(id?.trim(), |label| label == Exposure::Change).ok()?;
    Some(match operation.area.as_str() {
        "Releases" => Ability::ReleaseManage,
        _ => Ability::Manage,
    })
}

/// Runs one of them.
pub async fn call(
    tool: &Tool,
    api: &ApiClient,
    arguments: &Map<String, Value>,
    allowed: Allowed<'_>,
) -> Result<Value, ToolError> {
    let schema = Value::Object(tool.input_schema.as_ref().clone());
    arguments::check(&schema, arguments).map_err(ToolError::usage)?;
    let text = |name: &str| arguments.get(name).and_then(Value::as_str);
    let none = Map::new();
    let parameters = arguments
        .get("parameters")
        .and_then(Value::as_object)
        .unwrap_or(&none);
    let id = text("operation").unwrap_or_default().trim();
    match tool.name.as_ref() {
        "find" => {
            let limit = arguments.get("limit").and_then(Value::as_u64).unwrap_or(5);
            let question = text("question").unwrap_or_default();
            Ok(find::find(question, limit as usize, allowed))
        }
        "read_guide" => find::read_guide(text("topic").unwrap_or_default()),
        CHANGE => {
            let is_dry = arguments.get("dry_run") == Some(&Value::Bool(true));
            let once = text("idempotency_key");
            change(api, id, parameters, arguments.get("body"), once, is_dry).await
        }
        _ => read(api, id, parameters, text("path"), allowed).await,
    }
}

/// The operation behind `id` when it has the label that `wanted` accepts, or
/// where to go instead.
fn operation(
    id: &str,
    wanted: impl Fn(Exposure) -> bool,
) -> Result<(&'static Operation, Exposure), ToolError> {
    let found = contract::operation(id).zip(exposure::of(id));
    let instead = match found {
        Some((operation, exposure)) if wanted(exposure) => return Ok((operation, exposure)),
        Some((_, Exposure::Never(reason))) => format!(
            "{id} is not for agents over MCP: {reason}. A person does it in the web app or with `oore api {id}`."
        ),
        Some((_, Exposure::Tool(tool))) => format!("{id} has its own tool. Call {tool}."),
        Some((_, Exposure::Change)) => format!("{id} changes something. Call {CHANGE}."),
        Some(_) => format!("{id} changes nothing. Call read_data."),
        None => format!("There is no operation {id}. Call find with what you want to do."),
    };
    Err(ToolError::usage(instead))
}

async fn read(
    api: &ApiClient,
    id: &str,
    parameters: &Map<String, Value>,
    path: Option<&str>,
    allowed: Allowed<'_>,
) -> Result<Value, ToolError> {
    let (operation, exposure) = operation(id, |label| {
        matches!(label, Exposure::Read | Exposure::AdminRead)
    })?;
    if exposure == Exposure::AdminRead && !allowed.read_admin {
        if !Ability::implied_by_role(allowed.role).contains(&Ability::ReadAdmin) {
            return Err(ToolError::role_not_allowed(id, allowed.role));
        }
        return Err(ToolError::admin_read_not_allowed());
    }
    arguments::check(&operation.parameters, parameters).map_err(ToolError::usage)?;
    let parameters = names::ids_for(&context(api), parameters).await?;
    let answer = api.get(&request_path(operation, &parameters)).await?;
    let data = match path {
        Some(path) => part(&answer, path)?.clone(),
        None => answer,
    };
    Ok(fit(id, data))
}

async fn change(
    api: &ApiClient,
    id: &str,
    parameters: &Map<String, Value>,
    body: Option<&Value>,
    idempotency_key: Option<&str>,
    is_dry: bool,
) -> Result<Value, ToolError> {
    let (operation, _) = operation(id, |label| label == Exposure::Change)?;
    if idempotency_key.is_some() && !operation.takes_idempotency_key {
        // Leaving it out quietly would let the agent think a retry is safe.
        return Err(ToolError::usage(format!(
            "{id} takes no idempotency_key. After a lost answer, read what is there before calling again."
        )));
    }
    let body_fields = operation.body();
    if let Some(name) = parameters.keys().find(|name| {
        operation.parameters["properties"]
            .get(name.as_str())
            .is_none()
            && body_fields
                .as_ref()
                .is_some_and(|body| body["properties"].get(name.as_str()).is_some())
    }) {
        return Err(ToolError::usage(format!(
            "{name} goes in body, not in parameters."
        )));
    }
    arguments::check(&operation.parameters, parameters).map_err(ToolError::usage)?;
    if let Some(schema) = body_fields {
        // Only the names: the API checks the values and says more.
        let sent = body.and_then(Value::as_object);
        let known = schema["properties"].as_object();
        let unknown = sent.into_iter().flat_map(|body| body.keys()).find(|name| {
            known.is_some_and(|known| !known.is_empty() && !known.contains_key(*name))
        });
        let missing = schema["required"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|name| {
                name.as_str()
                    .is_some_and(|name| !sent.is_some_and(|body| body.contains_key(name)))
            });
        let problem = match (unknown, missing.and_then(Value::as_str)) {
            (Some(name), _) => format!("The body has no field {name}."),
            (None, Some(name)) => format!("The body needs {name}."),
            (None, None) => String::new(),
        };
        if !problem.is_empty() {
            return Err(ToolError::usage(format!(
                "{problem} It takes: {}. Call find with {id} for what each is.",
                operation.takes().join(", ")
            )));
        }
    } else if body.is_some_and(|body| body.as_object().is_some_and(|body| !body.is_empty())) {
        return Err(ToolError::usage(format!("{id} takes no body.")));
    }
    let cx = context(api);
    let parameters = names::ids_for(&cx, parameters).await?;
    let body = match body {
        Some(Value::Object(body)) => Some(Value::Object(names::ids_for(&cx, body).await?)),
        _ => None,
    };
    let path = request_path(operation, &parameters);
    if is_dry {
        return Ok(json!({
            "dry_run": true,
            "request": {"method": operation.method, "path": path, "body": body},
            "next": "Nothing was changed. Call again without dry_run to do it.",
        }));
    }
    let method = Method::from_bytes(operation.method.as_bytes())
        .map_err(|_| ToolError::usage(format!("{id} cannot be called")))?;
    let body = match (operation.body(), body) {
        (Some(_), None) => Some(json!({})),
        (_, body) => body,
    };
    let answer = api.send(method, &path, body, idempotency_key).await?;
    if answer.is_null() {
        return Ok(json!({"operation": id, "done": true}));
    }
    Ok(fit(id, answer))
}

/// A parameter as it goes into a URL.
fn text(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        other => other.to_string(),
    }
}

fn request_path(operation: &Operation, parameters: &Map<String, Value>) -> String {
    let mut path = operation.path.clone();
    let mut query = url::form_urlencoded::Serializer::new(String::new());
    for (name, value) in parameters {
        if operation.in_path.contains(name) {
            path = path.replace(&format!("{{{name}}}"), &urlencoding::encode(&text(value)));
            continue;
        }
        match value {
            Value::Null => {}
            Value::Array(items) => {
                for item in items {
                    query.append_pair(name, &text(item));
                }
            }
            value => {
                query.append_pair(name, &text(value));
            }
        }
    }
    let query = query.finish();
    if query.is_empty() {
        path
    } else {
        format!("{path}?{query}")
    }
}

/// The part of an answer at `path`, such as `build.steps` or `entries.0`.
fn part<'a>(answer: &'a Value, path: &str) -> Result<&'a Value, ToolError> {
    let mut at = answer;
    for key in path.split('.').filter(|key| !key.is_empty()) {
        at = match at {
            Value::Array(items) => key.parse().ok().and_then(|index: usize| items.get(index)),
            _ => at.get(key),
        }
        .ok_or_else(|| {
            let known = match at {
                Value::Object(fields) => {
                    let keys: Vec<&str> = fields.keys().map(String::as_str).collect();
                    format!("There are: {}.", keys.join(", "))
                }
                Value::Array(items) => format!("It is a list of {}.", items.len()),
                _ => "It holds a single value.".to_string(),
            };
            ToolError::usage(format!("path has no {key:?}. {known}"))
        })?;
    }
    Ok(at)
}

fn size(value: &Value) -> usize {
    value.to_string().len()
}

/// The answer, cut to [`MAX_ANSWER`]. A list loses its last items; anything
/// else that is too large is described, so the agent can ask for a part.
fn fit(id: &str, mut data: Value) -> Value {
    let total = size(&data);
    if total <= MAX_ANSWER {
        return json!({"operation": id, "data": data});
    }
    // The list that takes up the most, at the top or one level down.
    let largest = match &data {
        Value::Array(_) => Some(String::new()),
        Value::Object(fields) => fields
            .iter()
            .filter(|(_, value)| value.is_array())
            .max_by_key(|(_, value)| size(value))
            .map(|(key, _)| format!("/{}", key.replace('~', "~0").replace('/', "~1"))),
        _ => None,
    };
    if let Some(items) = largest
        .as_deref()
        .and_then(|pointer| data.pointer_mut(pointer))
        .and_then(Value::as_array_mut)
    {
        let all = items.len();
        let list: usize = items.iter().map(|item| size(item) + 1).sum();
        let mut left = MAX_ANSWER.saturating_sub(total - list);
        let shown = items
            .iter()
            .take_while(|item| {
                let size = size(item) + 1;
                let fits = size <= left;
                left = left.saturating_sub(size);
                fits
            })
            .count();
        if shown > 0 {
            items.truncate(shown);
            return json!({
                "operation": id,
                "data": data,
                "truncated": {
                    "shown": shown,
                    "of": all,
                    "next": "Narrow the parameters, page with limit and offset where the operation has them, or pass path to read one item.",
                },
            });
        }
    }
    let parts: Map<String, Value> = match &data {
        Value::Object(fields) => fields
            .iter()
            .map(|(key, value)| (key.clone(), json!(size(value))))
            .collect(),
        Value::Array(items) => items
            .iter()
            .enumerate()
            .take(50)
            .map(|(index, item)| (index.to_string(), json!(size(item))))
            .collect(),
        _ => Map::new(),
    };
    json!({
        "operation": id,
        "too_large": {
            "bytes": total,
            "part_bytes": parts,
            "next": "Pass path to read one of these parts.",
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parameters_go_into_the_path_and_query() {
        let operation = contract::operation("get_build_size_report").unwrap();
        let parameters = json!({"build_id": "a/../b", "none": null, "x": "1 2", "n": 3});
        assert_eq!(
            request_path(operation, parameters.as_object().unwrap()),
            "/v1/builds/a%2F..%2Fb/sizes?n=3&x=1+2"
        );
    }

    #[test]
    fn large_answers_are_cut_and_say_so() {
        let small = json!({"entries": [1, 2]});
        assert_eq!(fit("x", small.clone())["data"], small);

        let entries: Vec<Value> = (0..1000)
            .map(|id| json!({"id": id, "text": "x".repeat(100)}))
            .collect();
        let cut = fit("x", json!({"entries": entries, "total": 1000}));
        assert!(size(&cut) < MAX_ANSWER + 1000);
        let shown = cut["data"]["entries"].as_array().unwrap().len();
        assert!(shown > 200);
        assert_eq!(cut["truncated"]["shown"], shown);
        assert_eq!(cut["truncated"]["of"], 1000);
        assert_eq!(cut["data"]["total"], 1000);

        let blob = json!({"build": {"config": "x".repeat(MAX_ANSWER)}, "id": 1});
        let described = fit("x", blob);
        assert!(described.get("data").is_none());
        assert!(
            described["too_large"]["part_bytes"]["build"]
                .as_u64()
                .unwrap()
                > 40_000
        );
    }

    #[test]
    fn path_picks_a_part_or_says_what_there_is() {
        let answer = json!({"build": {"steps": [{"name": "Install"}]}});
        assert_eq!(part(&answer, "build.steps.0.name").unwrap(), "Install");
        let error = part(&answer, "build.stpes").unwrap_err();
        assert!(error.message.contains("There are: steps."));
    }
}

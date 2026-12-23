//! `find_data` and `read_data`: everything an agent may read that has no
//! tool of its own.
//!
//! Both work from the API contract and the labels in [`super::exposure`], so
//! a new `GET` operation becomes readable by labelling it. `read_data` sends
//! `GET` requests only, and only to operations labelled readable.

use std::sync::{Arc, LazyLock};

use rmcp::model::{Tool, ToolAnnotations};
use serde_json::{Map, Value, json};

use super::answer::ToolError;
use super::arguments;
use super::client::ApiClient;
use super::exposure::{self, Exposure};

/// How much of an answer one call returns, in bytes of JSON. About 10,000
/// tokens.
const MAX_ANSWER: usize = 40_000;

/// The two tools that are not operations of `oore-ops`: they work from this
/// daemon's own contract. `oore api` is the command that does the same.
pub static TOOLS: LazyLock<[Tool; 2]> = LazyLock::new(|| {
    let find = json!({
        "type": "object",
        "properties": {
            "question": {"type": "string", "description": "What you want to know, in a few words, such as \"build success rate\"."},
            "limit": {"type": "integer", "minimum": 1, "maximum": 20, "default": 5},
        },
        "required": ["question"],
        "additionalProperties": false,
    });
    let found = json!({
        "type": "object",
        "properties": {
            "found": {"type": "array", "items": {"type": "object"}, "description": "Operations: operation, what, parameters, required, returns. Those with use_tool have their own tool."},
            "also_readable": {"type": "array", "items": {"type": "string"}, "description": "Every other readable operation, by name."},
            "next": {"type": "string"},
        },
        "required": ["found", "also_readable"],
    });
    let read = json!({
        "type": "object",
        "properties": {
            "operation": {"type": "string", "description": "The operation, from find_data."},
            "parameters": {"type": "object", "additionalProperties": true, "description": "Its parameters by name, as find_data lists them. Apps, pipelines and builds go by ID."},
            "path": {"type": "string", "description": "Only this part of the answer, such as build.config_snapshot or entries.0."},
        },
        "required": ["operation"],
        "additionalProperties": false,
    });
    let tool = |name, title, about, input| {
        Tool::new(name, about, object(input))
            .with_title(title)
            .with_annotations(ToolAnnotations::new().read_only(true).open_world(false))
    };
    [
        tool(
            "find_data",
            "Find other data",
            "Finds what else can be read when no other tool fits: insights and trends, app sizes, \
             test results, members, runners, feedback, store vitals, settings, the audit log and \
             more. Returns operations with their parameters, to read with read_data.",
            find,
        )
        .with_raw_output_schema(object(found)),
        // What it answers depends on the operation, so no schema fits.
        tool(
            "read_data",
            "Read other data",
            "Reads one operation that find_data returned. Changes nothing. Use a tool of its own \
             where there is one: its answer is smaller.",
            read,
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

/// Runs one of the two.
pub async fn call(
    tool: &Tool,
    api: &ApiClient,
    arguments: &Map<String, Value>,
    may_read_admin: bool,
) -> Result<Value, ToolError> {
    let schema = Value::Object(tool.input_schema.as_ref().clone());
    arguments::check(&schema, arguments).map_err(ToolError::usage)?;
    let text = |name: &str| arguments.get(name).and_then(Value::as_str);
    if tool.name == "find_data" {
        let limit = arguments.get("limit").and_then(Value::as_u64).unwrap_or(5);
        let question = text("question").unwrap_or_default();
        return Ok(find(question, limit as usize, may_read_admin));
    }
    let none = Map::new();
    let parameters = arguments.get("parameters").and_then(Value::as_object);
    read(
        api,
        text("operation").unwrap_or_default().trim(),
        parameters.unwrap_or(&none),
        text("path"),
        may_read_admin,
    )
    .await
}

struct Operation {
    id: String,
    path: String,
    area: String,
    summary: String,
    description: String,
    exposure: Exposure,
    /// The parameters as one object schema.
    parameters: Value,
    /// Names of the parameters that are part of the path.
    in_path: Vec<String>,
    /// The fields of the answer.
    returns: Vec<String>,
}

/// The operations an agent can reach, in the contract's order.
static OPERATIONS: LazyLock<Vec<Operation>> = LazyLock::new(|| {
    let spec: Value = serde_json::from_str(crate::meta::OPENAPI_JSON).unwrap_or_default();
    let mut operations = Vec::new();
    for (path, methods) in spec["paths"].as_object().into_iter().flatten() {
        let operation = &methods["get"];
        let Some(id) = operation["operationId"].as_str() else {
            continue;
        };
        let Some(exposure) = exposure::of(id).filter(|e| !matches!(e, Exposure::Never(_))) else {
            continue;
        };
        operations.push(read_operation(&spec, path, id, operation, exposure));
    }
    operations
});

/// The schema a `$ref` points at, or the schema itself.
fn resolve<'a>(spec: &'a Value, schema: &'a Value) -> &'a Value {
    schema["$ref"]
        .as_str()
        .and_then(|reference| spec.pointer(reference.trim_start_matches('#')))
        .unwrap_or(schema)
}

fn read_operation(
    spec: &Value,
    path: &str,
    id: &str,
    operation: &Value,
    exposure: Exposure,
) -> Operation {
    let text = |key: &str| operation[key].as_str().unwrap_or_default().to_string();
    let mut properties = Map::new();
    let mut required = Vec::new();
    let mut in_path = Vec::new();
    for parameter in operation["parameters"].as_array().into_iter().flatten() {
        let Some(name) = parameter["name"].as_str() else {
            continue;
        };
        match parameter["in"].as_str() {
            Some("path") => in_path.push(name.to_string()),
            Some("query") => {}
            _ => continue,
        }
        let mut schema = Map::new();
        let from = resolve(spec, &parameter["schema"]);
        for key in ["type", "enum", "items", "minimum", "maximum"] {
            if let Some(value) = from.get(key) {
                schema.insert(key.to_string(), value.clone());
            }
        }
        if let Some(description) = parameter.get("description") {
            schema.insert("description".to_string(), description.clone());
        }
        if parameter["required"] == true {
            required.push(name);
        }
        properties.insert(name.to_string(), Value::Object(schema));
    }
    let answer = resolve(
        spec,
        &operation["responses"]["200"]["content"]["application/json"]["schema"],
    );
    Operation {
        id: id.to_string(),
        path: path.to_string(),
        area: operation["tags"][0]
            .as_str()
            .unwrap_or_default()
            .to_string(),
        summary: text("summary"),
        description: text("description"),
        exposure,
        parameters: json!({"type": "object", "properties": properties, "required": required}),
        in_path,
        returns: answer["properties"]
            .as_object()
            .map(|fields| fields.keys().cloned().collect())
            .unwrap_or_default(),
    }
}

/// The words of a question or an operation, in lower case and without a
/// plural "s", so "secrets" finds "secret". The API calls an app a project
/// and a person a user.
fn words(text: &str) -> Vec<String> {
    text.split(|c: char| !c.is_alphanumeric())
        .filter(|word| word.len() > 1)
        .map(|word| {
            let word = word.to_lowercase();
            let stem = match word.strip_suffix('s') {
                Some(stem) if stem.len() > 2 && !stem.ends_with('s') => stem,
                _ => &word,
            };
            match stem {
                "app" => "project",
                "person" | "people" => "user",
                stem => stem,
            }
            .to_string()
        })
        .collect()
}

/// How well each operation fits the question. A word counts most in an
/// operation's name, then in its area and summary, then in its description
/// and answer. A word that many operations have says little.
fn scores(question: &str) -> Vec<(f64, &'static Operation)> {
    let texts: Vec<[Vec<String>; 3]> = OPERATIONS
        .iter()
        .map(|operation| {
            [
                words(&operation.id),
                words(&format!("{} {}", operation.area, operation.summary)),
                words(&format!(
                    "{} {}",
                    operation.description,
                    operation.returns.join(" ")
                )),
            ]
        })
        .collect();
    let mut scores: Vec<(f64, &Operation)> = OPERATIONS
        .iter()
        .map(|operation| (0.0, operation))
        .collect();
    for word in words(question) {
        let in_text = |text: &[Vec<String>; 3]| text.iter().position(|part| part.contains(&word));
        let having = texts.iter().filter(|text| in_text(text).is_some()).count();
        let weight = (texts.len() as f64 / having.max(1) as f64).ln();
        for (text, (score, _)) in texts.iter().zip(&mut scores) {
            if let Some(part) = in_text(text) {
                *score += weight * [6.0, 3.0, 1.0][part];
            }
        }
    }
    for (score, operation) in &mut scores {
        if operation.id == question.trim() {
            *score = f64::INFINITY;
        }
    }
    scores.retain(|(score, _)| *score > 0.0);
    // Stable, so equal scores keep the contract's order.
    scores.sort_by(|(a, _), (b, _)| b.total_cmp(a));
    scores
}

fn find(question: &str, limit: usize, may_read_admin: bool) -> Value {
    let found = scores(question);
    let shown = &found[..found.len().min(limit)];
    // Word matching misses questions such as "who deleted the pipeline", so
    // the agent also gets every other name to choose from.
    let others: Vec<&str> = OPERATIONS
        .iter()
        .filter(|operation| !matches!(operation.exposure, Exposure::Tool(_)))
        .filter(|operation| !shown.iter().any(|(_, found)| found.id == operation.id))
        .map(|operation| operation.id.as_str())
        .collect();
    json!({
        "found": shown
            .iter()
            .map(|(_, operation)| describe(operation, may_read_admin))
            .collect::<Vec<_>>(),
        "also_readable": others,
        "next": "Read one with read_data. If one of also_readable fits better, call find_data with its name for its parameters.",
    })
}

fn describe(operation: &Operation, may_read_admin: bool) -> Value {
    let mut out = json!({"what": operation.summary, "area": operation.area});
    if let Exposure::Tool(tool) = operation.exposure {
        out["use_tool"] = json!(tool);
        return out;
    }
    out["operation"] = json!(operation.id);
    out["parameters"] = operation.parameters["properties"].clone();
    out["required"] = operation.parameters["required"].clone();
    out["returns"] = json!(operation.returns);
    if operation.exposure == Exposure::AdminRead && !may_read_admin {
        out["needs"] = json!("A token with the read_admin ability. This one does not have it.");
    }
    out
}

async fn read(
    api: &ApiClient,
    id: &str,
    parameters: &Map<String, Value>,
    path: Option<&str>,
    may_read_admin: bool,
) -> Result<Value, ToolError> {
    let Some(operation) = OPERATIONS.iter().find(|operation| operation.id == id) else {
        return Err(ToolError::usage(match exposure::of(id) {
            Some(Exposure::Never(reason)) => {
                format!("{id} cannot be read over MCP: {reason}.")
            }
            Some(Exposure::Tool(tool)) => format!("{id} has its own tool. Call {tool}."),
            _ => format!("There is no readable operation {id}. Call find_data to find one."),
        }));
    };
    match operation.exposure {
        Exposure::Tool(tool) => {
            return Err(ToolError::usage(format!(
                "{id} has its own tool. Call {tool}."
            )));
        }
        Exposure::AdminRead if !may_read_admin => return Err(ToolError::admin_read_not_allowed()),
        _ => {}
    }
    arguments::check(&operation.parameters, parameters).map_err(ToolError::usage)?;
    let answer = api.get(&request_path(operation, parameters)).await?;
    let data = match path {
        Some(path) => part(&answer, path)?.clone(),
        None => answer,
    };
    Ok(fit(id, data))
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

    fn first(question: &str) -> String {
        let found = find(question, 5, true);
        let first = &found["found"][0];
        first["operation"]
            .as_str()
            .or(first["use_tool"].as_str())
            .unwrap_or_default()
            .to_string()
    }

    #[test]
    fn questions_find_the_right_operation() {
        for (question, expected) in [
            ("audit log", "list_audit_logs"),
            ("all users and their roles", "list_users"),
            ("build success rate trends", "get_build_trends"),
            ("app size report of a build", "get_build_size_report"),
            ("members of a project", "list_project_members"),
            ("runners online", "list_runners"),
            ("tester feedback recent", "list_recent_feedback"),
            ("store crash vitals", "get_store_vitals"),
            ("release freezes", "list_release_freezes"),
            ("notification channels", "list_notification_channels"),
            ("which API tokens exist", "list_api_tokens"),
            ("failed tests of a build", "get_build_test_results"),
            ("retention policy", "get_retention_policy"),
            ("list builds", "list_builds"),
        ] {
            assert_eq!(first(question), expected, "{question}");
        }
        let nothing = find("zzzz", 5, true);
        assert_eq!(nothing["found"], json!([]));
        let others = nothing["also_readable"].as_array().unwrap();
        assert!(others.contains(&json!("list_audit_logs")));
        assert!(!others.contains(&json!("list_builds")));
        // Any of those names finds its operation.
        for name in others {
            assert_eq!(first(name.as_str().unwrap()), *name);
        }
    }

    #[test]
    fn plain_questions_find_the_operation_among_the_first_three() {
        for (question, expected) in [
            ("average build duration over time", "get_build_trends"),
            ("which runner is offline", "list_runners"),
            ("runner disk space", "get_runner"),
            ("who installed this build", "list_build_installs"),
            ("crash rate in the store", "get_store_vitals"),
            ("is there a release freeze", "list_release_freezes"),
            (
                "what secrets does the pipeline have",
                "list_pipeline_secrets",
            ),
            (
                "when does the iOS certificate expire",
                "get_pipeline_ios_signing",
            ),
            ("android keystore", "get_pipeline_android_signing"),
            ("which devices are registered", "list_pipeline_ios_devices"),
            (
                "google play settings of a pipeline",
                "get_pipeline_google_play_publish",
            ),
            ("where are notifications sent", "list_notification_channels"),
            (
                "is an update of Oore available",
                "get_runtime_update_status",
            ),
            ("connected GitHub repositories", "list_repositories"),
            ("release notes of a version", "get_release_notes"),
            ("environments of an app", "list_project_environments"),
            ("AI settings", "get_ai_settings"),
            ("my inbox", "get_inbox"),
            ("open incidents", "list_operator_incidents"),
            ("full pipeline configuration", "get_pipeline"),
        ] {
            let found = find(question, 3, true);
            let names: Vec<&str> = found["found"]
                .as_array()
                .unwrap()
                .iter()
                .filter_map(|o| o["operation"].as_str().or(o["use_tool"].as_str()))
                .collect();
            assert!(names.contains(&expected), "{question}: {names:?}");
        }
    }

    #[test]
    fn every_path_parameter_is_known_and_required() {
        for operation in OPERATIONS.iter() {
            let required = operation.parameters["required"].as_array().unwrap();
            assert_eq!(
                operation.path.matches('{').count(),
                operation.in_path.len(),
                "{}",
                operation.id
            );
            for name in &operation.in_path {
                assert!(required.contains(&json!(name)), "{} {name}", operation.id);
            }
        }
    }

    #[test]
    fn parameters_go_into_the_path_and_query() {
        let operation = OPERATIONS
            .iter()
            .find(|operation| operation.id == "get_build_size_report")
            .unwrap();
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

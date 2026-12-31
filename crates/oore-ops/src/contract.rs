//! The API contract, read for people and agents: which operations there are
//! and what each takes.

use std::sync::LazyLock;

use serde_json::{Map, Value, json};

/// The OpenAPI document this version of Oore was built with.
pub const OPENAPI: &str = include_str!("../../../contracts/openapi.json");

static SPEC: LazyLock<Value> = LazyLock::new(|| serde_json::from_str(OPENAPI).unwrap_or_default());

/// The largest description of a request body, in bytes of JSON. Inner
/// objects are named instead of spelled out to stay under it.
const MAX_BODY: usize = 6_000;

const METHODS: [&str; 5] = ["get", "post", "put", "patch", "delete"];

/// One operation of the API.
#[derive(Debug)]
pub struct Operation {
    pub id: String,
    /// In upper case.
    pub method: String,
    pub path: String,
    pub area: String,
    pub summary: String,
    pub about: String,
    /// The path and query parameters as one object schema.
    pub parameters: Value,
    /// Names of the parameters that are part of the path.
    pub in_path: Vec<String>,
    /// The fields of the answer.
    pub returns: Vec<String>,
    /// Whether it takes `Idempotency-Key`, so a retry of a call whose answer
    /// got lost does not do the work twice.
    pub takes_idempotency_key: bool,
    body: Option<&'static Value>,
}

/// Every operation, in the contract's order.
pub static OPERATIONS: LazyLock<Vec<Operation>> = LazyLock::new(|| {
    let mut operations = Vec::new();
    for (path, methods) in SPEC["paths"].as_object().into_iter().flatten() {
        for method in METHODS {
            let operation = &methods[method];
            if let Some(id) = operation["operationId"].as_str() {
                operations.push(read(path, method, id, operation));
            }
        }
    }
    operations
});

pub fn operation(id: &str) -> Option<&'static Operation> {
    OPERATIONS.iter().find(|operation| operation.id == id)
}

/// The operation that `method` on `path` calls, such as `PUT` on
/// `/v1/projects/p1`. A fixed segment wins over a parameter in its place.
pub fn operation_at(method: &str, path: &str) -> Option<&'static Operation> {
    let wanted: Vec<&str> = path.split('/').collect();
    OPERATIONS
        .iter()
        .filter(|operation| {
            let parts: Vec<&str> = operation.path.split('/').collect();
            operation.method == method
                && parts.len() == wanted.len()
                && parts
                    .iter()
                    .zip(&wanted)
                    .all(|(part, wanted)| part.starts_with('{') || part == wanted)
        })
        .min_by_key(|operation| operation.in_path.len())
}

/// A named schema of the contract, spelled out.
pub fn schema(name: &str) -> Option<Value> {
    let schema = SPEC["components"]["schemas"].get(name)?;
    Some(fitting(schema))
}

/// The schema a `$ref` points at, or the schema itself.
fn resolve(schema: &'static Value) -> &'static Value {
    schema["$ref"]
        .as_str()
        .and_then(|reference| SPEC.pointer(reference.trim_start_matches('#')))
        .unwrap_or(schema)
}

fn read(path: &str, method: &str, id: &str, operation: &'static Value) -> Operation {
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
        let from = resolve(&parameter["schema"]);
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
    let answer = resolve(&operation["responses"]["200"]["content"]["application/json"]["schema"]);
    Operation {
        id: id.to_string(),
        method: method.to_uppercase(),
        path: path.to_string(),
        area: operation["tags"][0]
            .as_str()
            .unwrap_or_default()
            .to_string(),
        summary: text("summary"),
        about: text("description"),
        parameters: json!({"type": "object", "properties": properties, "required": required}),
        in_path,
        returns: names(answer),
        takes_idempotency_key: operation["parameters"]
            .as_array()
            .into_iter()
            .flatten()
            .any(|parameter| parameter["in"] == "header" && parameter["name"] == "Idempotency-Key"),
        body: operation["requestBody"]["content"]["application/json"].get("schema"),
    }
}

/// The names of an object's fields.
fn names(schema: &Value) -> Vec<String> {
    schema["properties"]
        .as_object()
        .map(|fields| fields.keys().cloned().collect())
        .unwrap_or_default()
}

impl Operation {
    /// Whether it serves runners, sign-in, first setup or webhooks, and so
    /// is never what someone looks for.
    pub fn is_internal(&self) -> bool {
        [
            "/v1/runners/{runner_id}/jobs",
            "/v1/runners/{runner_id}/claim",
            "/v1/runners/{runner_id}/heartbeat",
            "/v1/runners/register",
            "/v1/setup",
            "/v1/auth",
            "/v1/webhooks",
            "/v1/mcp",
            "/v1/web-push",
            "/v1/frontend",
        ]
        .iter()
        .any(|internal| self.path.starts_with(internal))
            || !self.path.starts_with("/v1/")
    }

    /// What the request body holds, with every inner object spelled out as
    /// far as that stays short.
    pub fn body(&self) -> Option<Value> {
        self.body.map(fitting)
    }

    /// The names of what it takes, those it needs first. Optional ones end
    /// in a question mark.
    pub fn takes(&self) -> Vec<String> {
        let body = self.body.map(|body| spell_out(body, 1));
        let mut needed = Vec::new();
        let mut optional = Vec::new();
        for schema in [Some(&self.parameters), body.as_ref()]
            .into_iter()
            .flatten()
        {
            for name in names(schema) {
                let is_required = schema["required"]
                    .as_array()
                    .is_some_and(|required| required.iter().any(|field| *field == *name));
                if is_required {
                    needed.push(name);
                } else {
                    optional.push(format!("{name}?"));
                }
            }
        }
        needed.extend(optional);
        needed
    }

    /// Everything there is to know before calling it.
    pub fn describe(&self) -> Value {
        let mut out = json!({
            "operation": self.id,
            "what": self.summary,
            "method": self.method,
            "path": self.path,
        });
        if !self.about.is_empty() {
            out["about"] = json!(self.about);
        }
        if !names(&self.parameters).is_empty() {
            out["parameters"] = self.parameters["properties"].clone();
            out["required"] = self.parameters["required"].clone();
        }
        if let Some(body) = self.body() {
            out["body"] = body;
        }
        if self.takes_idempotency_key {
            out["takes_idempotency_key"] = json!(true);
        }
        if !self.returns.is_empty() {
            out["returns"] = json!(self.returns);
        }
        out
    }
}

/// `schema` with as many levels as fit in [`MAX_BODY`].
fn fitting(schema: &'static Value) -> Value {
    let mut spelled = spell_out(schema, 4);
    for depth in [3, 2, 1] {
        if spelled.to_string().len() <= MAX_BODY {
            break;
        }
        spelled = spell_out(schema, depth);
    }
    spelled
}

/// The schema without references and without what a caller has no use for.
/// Objects below `depth` levels only say their name, which [`schema`] takes.
fn spell_out(schema: &'static Value, depth: usize) -> Value {
    let named = schema["$ref"]
        .as_str()
        .and_then(|reference| reference.rsplit('/').next());
    let from = resolve(schema);
    let mut out = Map::new();

    let variants: Vec<&'static Value> = ["oneOf", "anyOf", "allOf"]
        .iter()
        .filter_map(|key| from[*key].as_array())
        .flatten()
        .filter(|variant| variant["type"] != "null")
        .collect();
    if let [only] = variants.as_slice() {
        if let Value::Object(only) = spell_out(only, depth) {
            out = only;
        }
    } else if !variants.is_empty() {
        let fixed: Vec<Value> = variants
            .iter()
            .filter_map(|variant| variant["enum"].as_array())
            .flatten()
            .cloned()
            .collect();
        if fixed.len() >= variants.len() {
            out.insert("enum".into(), json!(fixed));
        } else if depth > 0 {
            let variants: Vec<Value> = variants.iter().map(|v| spell_out(v, depth - 1)).collect();
            out.insert("one_of".into(), json!(variants));
        }
    }

    match &from["type"] {
        Value::Array(kinds) => {
            if let Some(kind) = kinds.iter().find(|kind| *kind != "null") {
                out.insert("type".into(), kind.clone());
            }
        }
        Value::Null => {}
        kind => {
            out.insert("type".into(), kind.clone());
        }
    }
    for key in ["enum", "minimum", "maximum", "maxLength"] {
        if let Some(value) = from.get(key) {
            out.insert(key.into(), value.clone());
        }
    }
    for described in [from, schema] {
        if let Some(description) = described.get("description") {
            out.insert("description".into(), description.clone());
        }
    }
    if let Some(items) = from.get("items") {
        out.insert("items".into(), spell_out(items, depth));
    }
    if let Some(Value::Object(properties)) = from.get("properties") {
        if depth == 0 {
            if let Some(name) = named {
                out.insert("schema".into(), json!(name));
            }
        } else {
            let properties: Map<String, Value> = properties
                .iter()
                .filter(|(_, property)| property["deprecated"] != true)
                .map(|(name, property)| (name.clone(), spell_out(property, depth - 1)))
                .collect();
            out.insert("properties".into(), Value::Object(properties));
            if let Some(required) = from.get("required") {
                out.insert("required".into(), required.clone());
            }
        }
    }
    Value::Object(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_operation_says_what_it_takes() {
        let create = operation("create_project").unwrap();
        assert_eq!(create.method, "POST");
        assert_eq!(create.takes()[0], "name");
        assert!(create.takes().contains(&"repository_id?".to_string()));
        let body = create.body().unwrap();
        assert_eq!(body["properties"]["name"]["type"], "string");
        assert!(!body.to_string().contains("$ref"));

        let update = operation("update_project").unwrap();
        assert_eq!(update.takes()[0], "project_id");
    }

    #[test]
    fn bodies_stay_short_and_name_what_they_leave_out() {
        fn left_out(value: &Value, found: &mut Vec<String>) {
            if let Some(name) = value["schema"].as_str() {
                found.push(name.to_string());
            }
            match value {
                Value::Object(map) => map.values().for_each(|value| left_out(value, found)),
                Value::Array(items) => items.iter().for_each(|value| left_out(value, found)),
                _ => {}
            }
        }
        for operation in OPERATIONS.iter() {
            let Some(body) = operation.body() else {
                continue;
            };
            let size = body.to_string().len();
            assert!(size <= MAX_BODY, "{}: {size}", operation.id);
            let mut names = Vec::new();
            left_out(&body, &mut names);
            for name in names {
                assert!(schema(&name).is_some(), "{}: {name}", operation.id);
            }
        }
        let deepest = spell_out(operation("update_pipeline").unwrap().body.unwrap(), 1);
        assert_eq!(
            deepest["properties"]["execution_config"]["schema"],
            "PipelineExecutionConfig"
        );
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
}

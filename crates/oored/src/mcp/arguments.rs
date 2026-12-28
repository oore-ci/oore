//! Checks a tool call's arguments against the tool's input schema, so a
//! misspelled filter is an error and not an answer about everything.
//!
//! Covers the JSON Schema keywords the tools use; a test fails when a tool's
//! schema starts using another.

use serde_json::{Map, Value};

/// The keywords [`check`] knows. `description`, `default` and `title` say
/// nothing about what is valid.
#[cfg(test)]
const KEYWORDS: &[&str] = &[
    "type",
    "properties",
    "required",
    "additionalProperties",
    "items",
    "enum",
    "minimum",
    "maximum",
    "exclusiveMinimum",
    "maxLength",
    "description",
    "default",
    "title",
];

/// Checks `value` against an object schema. The error names the argument
/// and what it should be.
pub fn check(schema: &Value, value: &Map<String, Value>) -> Result<(), String> {
    check_object(schema, value, "")
}

fn check_object(schema: &Value, value: &Map<String, Value>, at: &str) -> Result<(), String> {
    let name = |key: &str| {
        if at.is_empty() {
            key.to_string()
        } else {
            format!("{at}.{key}")
        }
    };
    // An object that lists no properties takes any.
    let Some(properties) = schema.get("properties").and_then(Value::as_object) else {
        return Ok(());
    };
    for (key, item) in value {
        match properties.get(key) {
            None if schema.get("additionalProperties") == Some(&Value::Bool(true)) => {}
            // Clients send null for an optional argument they leave out.
            Some(_) if item.is_null() => {}
            Some(property) => check_value(property, item, &name(key))?,
            None => {
                let known: Vec<&str> = properties.keys().map(String::as_str).collect();
                return Err(if known.is_empty() {
                    format!("There is no argument {}. The tool takes none.", name(key))
                } else {
                    format!(
                        "There is no argument {}. Use {}.",
                        name(key),
                        known.join(", ")
                    )
                });
            }
        }
    }
    let required = schema.get("required").and_then(Value::as_array);
    for key in required.into_iter().flatten().filter_map(Value::as_str) {
        if value.get(key).is_none_or(Value::is_null) {
            return Err(format!("{} is required", name(key)));
        }
    }
    Ok(())
}

fn check_value(schema: &Value, value: &Value, at: &str) -> Result<(), String> {
    let kind = schema.get("type").and_then(Value::as_str);
    let (matches, wanted) = match kind {
        Some("string") => (value.is_string(), "a string"),
        Some("integer") => (value.is_i64() || value.is_u64(), "a whole number"),
        Some("number") => (value.is_number(), "a number"),
        Some("boolean") => (value.is_boolean(), "true or false"),
        Some("array") => (value.is_array(), "a list"),
        Some("object") => (value.is_object(), "an object"),
        _ => (true, ""),
    };
    if !matches {
        return Err(format!("{at} must be {wanted}"));
    }
    if let Some(allowed) = schema.get("enum").and_then(Value::as_array)
        && !allowed.contains(value)
    {
        let allowed: Vec<&str> = allowed.iter().filter_map(Value::as_str).collect();
        return Err(format!("{at} must be one of {}", allowed.join(", ")));
    }
    let bound = |key: &str| schema.get(key).and_then(Value::as_f64);
    if let Some(number) = value.as_f64() {
        if let Some(min) = bound("minimum").filter(|min| number < *min) {
            return Err(format!("{at} must be at least {min}"));
        }
        if let Some(min) = bound("exclusiveMinimum").filter(|min| number <= *min) {
            return Err(format!("{at} must be above {min}"));
        }
        if let Some(max) = bound("maximum").filter(|max| number > *max) {
            return Err(format!("{at} must be at most {max}"));
        }
    }
    if let (Some(text), Some(max)) = (value.as_str(), bound("maxLength"))
        && text.chars().count() as f64 > max
    {
        return Err(format!("{at} must be at most {max} characters"));
    }
    if let (Some(items), Some(schema)) = (value.as_array(), schema.get("items")) {
        for (index, item) in items.iter().enumerate() {
            check_value(schema, item, &format!("{at}[{index}]"))?;
        }
    }
    if let Some(object) = value.as_object() {
        check_object(schema, object, at)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn error(schema: &Value, arguments: Value) -> Option<String> {
        check(schema, arguments.as_object().unwrap()).err()
    }

    #[test]
    fn errors_name_the_argument_and_what_it_should_be() {
        let schema = json!({
            "type": "object",
            "properties": {
                "app": {"type": "string", "maxLength": 5},
                "limit": {"type": "integer", "minimum": 1, "maximum": 50},
                "fraction": {"type": "number", "exclusiveMinimum": 0},
                "platforms": {"type": "array", "items": {"type": "string", "enum": ["android", "ios"]}},
                "locales": {"type": "array", "items": {
                    "type": "object",
                    "properties": {"locale": {"type": "string"}},
                    "required": ["locale"],
                }},
            },
            "required": ["app"],
            "additionalProperties": false,
        });
        for (arguments, expected) in [
            (json!({}), Some("app is required")),
            (json!({"app": null}), Some("app is required")),
            (json!({"app": 1}), Some("app must be a string")),
            (
                json!({"app": "123456"}),
                Some("app must be at most 5 characters"),
            ),
            (
                json!({"app": "a", "limit": "5"}),
                Some("limit must be a whole number"),
            ),
            (
                json!({"app": "a", "limit": 0}),
                Some("limit must be at least 1"),
            ),
            (
                json!({"app": "a", "limit": 51}),
                Some("limit must be at most 50"),
            ),
            (
                json!({"app": "a", "fraction": 0}),
                Some("fraction must be above 0"),
            ),
            (
                json!({"app": "a", "platforms": ["ios", "web"]}),
                Some("platforms[1] must be one of android, ios"),
            ),
            (
                json!({"app": "a", "locales": [{}]}),
                Some("locales[0].locale is required"),
            ),
            (
                json!({"app": "a", "limit": null, "platforms": ["ios"]}),
                None,
            ),
        ] {
            assert_eq!(error(&schema, arguments).as_deref(), expected);
        }
        let unknown = error(&schema, json!({"app": "a", "brunch": "main"})).unwrap();
        assert!(unknown.starts_with("There is no argument brunch. Use "));
        assert!(unknown.contains("platforms"));
    }

    #[test]
    fn every_tool_schema_uses_only_checked_keywords() {
        fn visit(schema: &Value) {
            for key in schema.as_object().unwrap().keys() {
                assert!(KEYWORDS.contains(&key.as_str()), "{key} is not checked");
            }
            if let Some(properties) = schema.get("properties") {
                properties.as_object().unwrap().values().for_each(visit);
            }
            if let Some(items) = schema.get("items") {
                visit(items);
            }
        }
        let own = crate::mcp::data::TOOLS
            .iter()
            .map(|tool| Value::Object(tool.input_schema.as_ref().clone()));
        let shared = oore_ops::REGISTRY
            .iter()
            .map(|entry| Value::Object((entry.input_schema)()));
        for schema in own.chain(shared) {
            visit(&schema);
            assert_eq!(schema["additionalProperties"], false, "{schema}");
        }
    }
}

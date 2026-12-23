//! The JSON Schemas a tool publishes, kept small: every client reads all of
//! them before it does anything.

use schemars::{JsonSchema, Schema, generate::SchemaSettings, transform::RecursiveTransform};
use serde_json::{Map, Value};

fn generate<T: JsonSchema>(settings: SchemaSettings) -> Schema {
    let mut schema = settings
        .with(|settings| {
            settings.inline_subschemas = true;
            settings.meta_schema = None;
        })
        .with_transform(RecursiveTransform(tidy))
        .into_generator()
        .into_root_schema_for::<T>();
    schema.remove("title");
    schema.remove("description");
    schema
}

/// What a tool takes.
pub fn input<T: JsonSchema>() -> Map<String, Value> {
    let mut schema = generate::<T>(SchemaSettings::draft2020_12());
    RecursiveTransform(drop_null).transform_root(&mut schema);
    // A tool without arguments, or without required ones, says so too.
    let object = schema.ensure_object();
    object
        .entry("properties")
        .or_insert_with(|| Value::Object(Map::new()));
    object
        .entry("required")
        .or_insert_with(|| Value::Array(Vec::new()));
    into_map(schema)
}

/// What a tool answers, once [`without_nulls`] went over it. Only the
/// top-level fields are described: the names below them speak for themselves,
/// and an answer shows its own value of an enum.
pub fn output<T: JsonSchema>() -> Map<String, Value> {
    let mut schema = generate::<T>(SchemaSettings::draft2020_12().for_serialize());
    RecursiveTransform(absent_when_null).transform_root(&mut schema);
    RecursiveTransform(drop_null).transform_root(&mut schema);
    RecursiveTransform(drop_enum).transform_root(&mut schema);
    if let Some(Value::Object(properties)) = schema.get_mut("properties") {
        for property in properties.values_mut() {
            let about = property
                .as_object_mut()
                .and_then(|property| property.remove("description"));
            strip_descriptions(property);
            if let (Some(property), Some(about)) = (property.as_object_mut(), about) {
                property.insert("description".into(), about);
            }
        }
    }
    into_map(schema)
}

trait TransformRoot {
    fn transform_root(self, schema: &mut Schema);
}

impl<T: schemars::transform::Transform> TransformRoot for T {
    fn transform_root(mut self, schema: &mut Schema) {
        self.transform(schema);
    }
}

fn into_map(schema: Schema) -> Map<String, Value> {
    match schema.to_value() {
        Value::Object(map) => map,
        _ => Map::new(),
    }
}

/// Drops what says nothing to a reader: number formats, and `oneOf` where
/// an `enum` will do, which is how documented variants come out.
fn tidy(schema: &mut Schema) {
    schema.remove("format");
    let Some(Value::Array(variants)) = schema.get("oneOf") else {
        return;
    };
    let names: Option<Vec<Value>> = variants
        .iter()
        .map(|variant| match variant.get("enum") {
            Some(Value::Array(names)) => Some(names.clone()),
            _ => Some(vec![variant.get("const")?.clone()]),
        })
        .collect::<Option<Vec<_>>>()
        .map(|names| names.concat());
    if let Some(names) = names {
        schema.remove("oneOf");
        schema.insert("type".into(), "string".into());
        schema.insert("enum".into(), Value::Array(names));
    }
}

/// Leaves out every field that is null, so an agent reads only what there is
/// and a view needs no attribute on each optional field.
pub fn without_nulls(value: &mut Value) {
    match value {
        Value::Object(map) => {
            map.retain(|_, value| !value.is_null());
            map.values_mut().for_each(without_nulls);
        }
        Value::Array(items) => items.iter_mut().for_each(without_nulls),
        _ => {}
    }
}

fn may_be_null(schema: &Value) -> bool {
    match (schema.get("type"), schema.get("anyOf")) {
        (Some(Value::String(kind)), _) => kind == "null",
        (Some(Value::Array(kinds)), _) => kinds.iter().any(|kind| kind == "null"),
        (_, Some(Value::Array(variants))) => variants.iter().any(may_be_null),
        _ => false,
    }
}

/// A field that may be null is not `required`, since then it is left out.
fn absent_when_null(schema: &mut Schema) {
    let Some(properties) = schema.get("properties").cloned() else {
        return;
    };
    if let Some(Value::Array(required)) = schema.get_mut("required") {
        required.retain(|name| {
            name.as_str()
                .and_then(|name| properties.get(name))
                .is_none_or(|property| !may_be_null(property))
        });
    }
}

/// Leaves the type of an enum and drops its list of names.
fn drop_enum(schema: &mut Schema) {
    if schema.get("type").is_some() {
        schema.remove("enum");
    }
}

/// An `Option` field is optional because it is not in `required`. That it may
/// also be null is only a second way to say the same thing.
fn drop_null(schema: &mut Schema) {
    if let Some(Value::Array(variants)) = schema.get_mut("anyOf") {
        variants.retain(|variant| !may_be_null(variant));
        if let [Value::Object(only)] = variants.as_mut_slice() {
            let only = std::mem::take(only);
            schema.remove("anyOf");
            for (keyword, value) in only {
                schema.insert(keyword, value);
            }
        }
    }
    if let Some(Value::Array(types)) = schema.get_mut("type") {
        types.retain(|kind| kind != "null");
        if let [only] = types.as_slice() {
            let only = only.clone();
            schema.insert("type".into(), only);
        }
    }
    if let Some(Value::Array(values)) = schema.get_mut("enum") {
        values.retain(|value| !value.is_null());
    }
}

/// Removes the `description` of every schema at or below `schema`, and not
/// a property that is called that.
fn strip_descriptions(schema: &mut Value) {
    let Value::Object(map) = schema else { return };
    map.remove("description");
    for (keyword, inner) in map {
        match (keyword.as_str(), inner) {
            ("properties", Value::Object(properties)) => {
                properties.values_mut().for_each(strip_descriptions);
            }
            ("anyOf" | "oneOf", Value::Array(variants)) => {
                variants.iter_mut().for_each(strip_descriptions);
            }
            ("items" | "additionalProperties", inner) => strip_descriptions(inner),
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[derive(JsonSchema)]
    #[allow(dead_code)]
    enum Colour {
        /// Like a rose.
        Red,
        Blue,
    }

    #[derive(JsonSchema)]
    #[allow(dead_code)]
    struct Inner {
        /// Never shown.
        size: i64,
    }

    #[derive(JsonSchema)]
    #[allow(dead_code)]
    struct Thing {
        /// The thing's name.
        name: String,
        colour: Option<Colour>,
        /// What is in it.
        inner: Option<Inner>,
    }

    #[test]
    fn answers_are_described_without_nulls_or_noise() {
        assert_eq!(
            Value::Object(output::<Thing>()),
            json!({
                "type": "object",
                "properties": {
                    "name": {"type": "string", "description": "The thing's name."},
                    "colour": {"type": "string"},
                    "inner": {
                        "type": "object",
                        "description": "What is in it.",
                        "properties": {"size": {"type": "integer"}},
                        "required": ["size"],
                    },
                },
                "required": ["name"],
            })
        );
    }

    #[test]
    fn nulls_are_left_out_at_every_depth() {
        let mut value = json!({"a": null, "b": [{"c": null, "d": 1}]});
        without_nulls(&mut value);
        assert_eq!(value, json!({"b": [{"d": 1}]}));
    }
}

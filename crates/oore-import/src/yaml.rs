//! Small helpers for reading YAML whose shape is only loosely known.

use serde_yaml::Value;

/// Merges `<<` keys into the mapping that holds them, all the way down.
/// Keys the mapping sets itself win, then the first merge that has a key.
fn merge(value: &mut Value) {
    match value {
        Value::Sequence(items) => items.iter_mut().for_each(merge),
        Value::Mapping(mapping) => {
            let mut merged = serde_yaml::Mapping::new();
            let mut inherited = Vec::new();
            for (key, mut child) in std::mem::take(mapping) {
                merge(&mut child);
                if key.as_str().is_some_and(|key| key.starts_with("<<")) {
                    inherited.push(child);
                } else {
                    merged.insert(key, child);
                }
            }
            for source in inherited {
                let sources = match source {
                    Value::Sequence(items) => items,
                    one => vec![one],
                };
                for source in sources {
                    if let Value::Mapping(source) = source {
                        for (key, child) in source {
                            if !merged.contains_key(&key) {
                                merged.insert(key, child);
                            }
                        }
                    }
                }
            }
            *mapping = merged;
        }
        _ => {}
    }
}

pub fn parse(text: &str) -> Result<Value, String> {
    // CI files repeat `<<: *anchor` in one mapping, which YAML reads as a
    // key written twice. Each gets its own key, and `merge` reads them all.
    let mut numbered = String::with_capacity(text.len());
    for (at, line) in text.lines().enumerate() {
        match line.trim_start().strip_prefix("<<:") {
            Some(rest) => {
                let indent = &line[..line.len() - line.trim_start().len()];
                numbered.push_str(&format!("{indent}\"<<{at}\":{rest}"));
            }
            None => numbered.push_str(line),
        }
        numbered.push('\n');
    }
    let mut value: Value = serde_yaml::from_str(&numbered).map_err(|error| error.to_string())?;
    merge(&mut value);
    Ok(value)
}

pub fn get<'a>(value: &'a Value, key: &str) -> Option<&'a Value> {
    value
        .as_mapping()?
        .get(key)
        .filter(|value| !value.is_null())
}

pub fn path<'a>(value: &'a Value, keys: &[&str]) -> Option<&'a Value> {
    keys.iter().try_fold(value, |value, key| get(value, key))
}

/// A scalar as text: `1.0` and `true` are text in a CI file's variables.
pub fn text(value: &Value) -> Option<String> {
    match value {
        Value::String(text) => Some(text.clone()),
        Value::Number(number) => Some(number.to_string()),
        Value::Bool(flag) => Some(flag.to_string()),
        _ => None,
    }
}

pub fn text_at(value: &Value, key: &str) -> Option<String> {
    get(value, key).and_then(text)
}

pub fn bool_at(value: &Value, key: &str) -> Option<bool> {
    match get(value, key)? {
        Value::Bool(flag) => Some(*flag),
        Value::String(text) => match text.as_str() {
            "true" | "yes" => Some(true),
            "false" | "no" => Some(false),
            _ => None,
        },
        _ => None,
    }
}

/// A list, or one value as a list of one.
pub fn items(value: &Value) -> Vec<&Value> {
    match value {
        Value::Sequence(items) => items.iter().collect(),
        Value::Null => Vec::new(),
        one => vec![one],
    }
}

pub fn texts(value: &Value) -> Vec<String> {
    items(value).into_iter().filter_map(text).collect()
}

pub fn texts_at(value: &Value, key: &str) -> Vec<String> {
    get(value, key).map(texts).unwrap_or_default()
}

/// The entries of a mapping with text keys, in file order.
pub fn entries(value: &Value) -> Vec<(String, &Value)> {
    value
        .as_mapping()
        .map(|mapping| {
            mapping
                .iter()
                .filter_map(|(key, value)| Some((text(key)?, value)))
                .collect()
        })
        .unwrap_or_default()
}

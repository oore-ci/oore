//! The fields of an `Event`, from the discovery document
//! <https://firebasecrashlytics.googleapis.com/$discovery/rest?version=v1alpha>.
//! It checks what a test seeds, writes values the way Google's JSON does,
//! and answers a `readMask`.

use serde_json::{Map, Value};

pub(super) enum Kind {
    Text,
    /// Written as a JSON string, as every `int64` is.
    Int64,
    Bool,
    /// `map<string, string>`.
    Map,
    Message(&'static [Field]),
    List(&'static Kind),
}

pub(super) struct Field {
    pub name: &'static str,
    pub kind: Kind,
    /// The stand-in fills it in; a test does not seed it.
    pub computed: bool,
}

const fn seeded(name: &'static str, kind: Kind) -> Field {
    Field {
        name,
        kind,
        computed: false,
    }
}

const fn computed(name: &'static str, kind: Kind) -> Field {
    Field {
        name,
        kind,
        computed: true,
    }
}

const FRAME: &[Field] = &[
    seeded("symbol", Kind::Text),
    seeded("file", Kind::Text),
    seeded("line", Kind::Int64),
    seeded("column", Kind::Int64),
    seeded("library", Kind::Text),
    seeded("owner", Kind::Text),
    seeded("blamed", Kind::Bool),
    seeded("address", Kind::Int64),
    seeded("offset", Kind::Int64),
];
const FRAMES: Kind = Kind::List(&Kind::Message(FRAME));

const EXCEPTION: &[Field] = &[
    seeded("type", Kind::Text),
    seeded("exceptionMessage", Kind::Text),
    seeded("title", Kind::Text),
    seeded("subtitle", Kind::Text),
    seeded("nested", Kind::Bool),
    seeded("blamed", Kind::Bool),
    seeded("frames", FRAMES),
];

const ERROR: &[Field] = &[
    seeded("title", Kind::Text),
    seeded("subtitle", Kind::Text),
    seeded("code", Kind::Int64),
    seeded("queue", Kind::Text),
    seeded("blamed", Kind::Bool),
    seeded("frames", FRAMES),
];

const THREAD: &[Field] = &[
    seeded("name", Kind::Text),
    seeded("title", Kind::Text),
    seeded("subtitle", Kind::Text),
    seeded("queue", Kind::Text),
    seeded("threadState", Kind::Text),
    seeded("threadId", Kind::Int64),
    seeded("sysThreadId", Kind::Int64),
    seeded("signal", Kind::Text),
    seeded("signalCode", Kind::Text),
    seeded("crashAddress", Kind::Int64),
    seeded("crashed", Kind::Bool),
    seeded("blamed", Kind::Bool),
    seeded("frames", FRAMES),
];

const BYTES: &[Field] = &[seeded("used", Kind::Int64), seeded("free", Kind::Int64)];

const LOG: &[Field] = &[seeded("logTime", Kind::Text), seeded("message", Kind::Text)];

const BREADCRUMB: &[Field] = &[
    seeded("eventTime", Kind::Text),
    seeded("title", Kind::Text),
    seeded("params", Kind::Map),
];

const VERSION: &[Field] = &[
    computed("displayName", Kind::Text),
    computed("displayVersion", Kind::Text),
    computed("buildVersion", Kind::Text),
    computed("tracks", Kind::List(&Kind::Message(TRACK))),
];
const TRACK: &[Field] = &[computed("type", Kind::Text), computed("title", Kind::Text)];

const DEVICE: &[Field] = &[
    computed("displayName", Kind::Text),
    computed("manufacturer", Kind::Text),
    computed("model", Kind::Text),
    computed("marketingName", Kind::Text),
    computed("companyName", Kind::Text),
    computed("architecture", Kind::Text),
    computed("formFactor", Kind::Text),
];

const OPERATING_SYSTEM: &[Field] = &[
    computed("displayName", Kind::Text),
    computed("os", Kind::Text),
    computed("displayVersion", Kind::Text),
    computed("modificationState", Kind::Text),
    computed("type", Kind::Text),
    computed("deviceType", Kind::Text),
];

const VARIANT: &[Field] = &[
    computed("id", Kind::Text),
    computed("sampleEvent", Kind::Text),
    computed("uri", Kind::Text),
];

const SIGNAL: &[Field] = &[
    computed("signal", Kind::Text),
    computed("description", Kind::Text),
];

const ISSUE: &[Field] = &[
    computed("name", Kind::Text),
    computed("id", Kind::Text),
    computed("title", Kind::Text),
    computed("subtitle", Kind::Text),
    computed("errorType", Kind::Text),
    computed("state", Kind::Text),
    computed("stateUpdateTime", Kind::Text),
    computed("signals", Kind::List(&Kind::Message(SIGNAL))),
    computed("firstSeenVersion", Kind::Text),
    computed("lastSeenVersion", Kind::Text),
    computed("firstSeenTime", Kind::Text),
    computed("lastSeenTime", Kind::Text),
    computed("sampleEvent", Kind::Text),
    computed("notesCount", Kind::Int64),
    computed("uri", Kind::Text),
    computed("variants", Kind::List(&Kind::Message(VARIANT))),
];

const USER: &[Field] = &[computed("id", Kind::Text)];

/// `Event`. The web-only fields (`browser`, `routePath`) are left out.
pub(super) const EVENT: &[Field] = &[
    computed("name", Kind::Text),
    computed("eventId", Kind::Text),
    computed("platform", Kind::Text),
    computed("bundleOrPackage", Kind::Text),
    computed("eventTime", Kind::Text),
    computed("receivedTime", Kind::Text),
    computed("issue", Kind::Message(ISSUE)),
    computed("issueVariant", Kind::Message(VARIANT)),
    computed("issueTitle", Kind::Text),
    computed("issueSubtitle", Kind::Text),
    computed("installationUuid", Kind::Text),
    computed("crashlyticsSessionId", Kind::Text),
    computed("version", Kind::Message(VERSION)),
    computed("device", Kind::Message(DEVICE)),
    computed("operatingSystem", Kind::Message(OPERATING_SYSTEM)),
    computed("user", Kind::Message(USER)),
    seeded("sessionId", Kind::Text),
    seeded("crashlyticsSdkVersion", Kind::Text),
    seeded("buildStamp", Kind::Text),
    seeded("appOrientation", Kind::Text),
    seeded("deviceOrientation", Kind::Text),
    seeded("processState", Kind::Text),
    seeded("memory", Kind::Message(BYTES)),
    seeded("storage", Kind::Message(BYTES)),
    seeded("customKeys", Kind::Map),
    seeded("logs", Kind::List(&Kind::Message(LOG))),
    seeded("breadcrumbs", Kind::List(&Kind::Message(BREADCRUMB))),
    seeded("blameFrame", Kind::Message(FRAME)),
    seeded("exceptions", Kind::List(&Kind::Message(EXCEPTION))),
    seeded("errors", Kind::List(&Kind::Message(ERROR))),
    seeded("threads", Kind::List(&Kind::Message(THREAD))),
];

fn field<'a>(fields: &'a [Field], name: &str) -> Option<&'a Field> {
    fields.iter().find(|field| field.name == name)
}

/// Checks the part of an event a test seeds against the documents, so a
/// test cannot seed a field Google does not have. Whole numbers given for an
/// `int64` become the strings Google writes.
pub(super) fn check_seed(detail: &mut Value) -> Result<(), String> {
    let Value::Object(object) = detail else {
        return Err("an event's detail is a JSON object".to_string());
    };
    for (name, value) in object.iter_mut() {
        match field(EVENT, name) {
            None => return Err(format!("Event has no field `{name}`")),
            Some(found) if found.computed => {
                return Err(format!(
                    "`{name}` is set by the stand-in from the event's other parts"
                ));
            }
            Some(found) => check(value, &found.kind, name)?,
        }
    }
    Ok(())
}

fn check(value: &mut Value, kind: &Kind, path: &str) -> Result<(), String> {
    if value.is_null() {
        return Ok(());
    }
    let wrong = |wanted: &str| Err(format!("`{path}` is {wanted} in the documents"));
    match kind {
        Kind::Text if value.is_string() => Ok(()),
        Kind::Text => wrong("a string"),
        Kind::Bool if value.is_boolean() => Ok(()),
        Kind::Bool => wrong("a boolean"),
        Kind::Int64 => {
            let whole = match &*value {
                Value::Number(number) => number.as_i64(),
                Value::String(text) => text.parse().ok(),
                _ => None,
            };
            match whole {
                Some(whole) => {
                    *value = Value::String(whole.to_string());
                    Ok(())
                }
                None => wrong("an int64"),
            }
        }
        Kind::Map => match value {
            Value::Object(entries) if entries.values().all(Value::is_string) => Ok(()),
            _ => wrong("a map of strings"),
        },
        Kind::Message(fields) => {
            let Value::Object(object) = value else {
                return wrong("an object");
            };
            for (name, value) in object.iter_mut() {
                let Some(found) = field(fields, name) else {
                    return Err(format!("`{path}` has no field `{name}` in the documents"));
                };
                check(value, &found.kind, &format!("{path}.{name}"))?;
            }
            Ok(())
        }
        Kind::List(of) => {
            let Value::Array(items) = value else {
                return wrong("a list");
            };
            for item in items {
                check(item, of, path)?;
            }
            Ok(())
        }
    }
}

/// An event as Google's JSON writes it: a field with its default value (an
/// empty string, zero, false, an empty list or message) is left out
/// (<https://protobuf.dev/programming-guides/json/>). The entries of a map
/// stay, whatever their value.
pub(super) fn written(event: Value) -> Value {
    write(event, &Kind::Message(EVENT)).unwrap_or_else(|| Value::Object(Map::new()))
}

fn write(value: Value, kind: &Kind) -> Option<Value> {
    match (value, kind) {
        (Value::Null, _) => None,
        (Value::String(text), Kind::Int64) => (text != "0").then_some(Value::String(text)),
        (Value::String(text), _) => (!text.is_empty()).then_some(Value::String(text)),
        (Value::Bool(set), _) => set.then_some(Value::Bool(true)),
        (Value::Object(entries), Kind::Message(fields)) => {
            let kept: Map<String, Value> = entries
                .into_iter()
                .filter_map(|(name, value)| {
                    let kind = &field(fields, &name)?.kind;
                    Some((name, write(value, kind)?))
                })
                .collect();
            (!kept.is_empty()).then_some(Value::Object(kept))
        }
        (Value::Object(entries), _) => (!entries.is_empty()).then_some(Value::Object(entries)),
        (Value::Array(items), Kind::List(of)) => {
            // An element of a list is a message of its own, and stays even
            // when every field of it is a default.
            let kept: Vec<Value> = items
                .into_iter()
                .map(|item| write(item, of).unwrap_or_else(|| Value::Object(Map::new())))
                .collect();
            (!kept.is_empty()).then_some(Value::Array(kept))
        }
        (other, _) => Some(other),
    }
}

/// The paths of a `readMask`: "a comma-separated list of fully qualified
/// names of fields", in either case. `None` is the whole event.
///
/// Not documented: what a path that names no field answers. Google's field
/// masks refuse one as an invalid argument, so the stand-in does.
pub(super) fn read_mask(mask: Option<&str>) -> Result<Option<Vec<Vec<String>>>, String> {
    let Some(mask) = mask.map(str::trim).filter(|mask| !mask.is_empty()) else {
        return Ok(None);
    };
    let mut paths = Vec::new();
    for raw in mask.split(',').map(str::trim) {
        if raw == "*" {
            return Ok(None);
        }
        let path: Vec<String> = raw.split('.').map(super::super::firebase::camel).collect();
        let mut fields = Some(EVENT);
        for (at, part) in path.iter().enumerate() {
            let known = fields.and_then(|fields| field(fields, part));
            let Some(found) = known else {
                // Under a map every key is a path.
                if fields.is_none() && at > 0 {
                    break;
                }
                return Err(format!(
                    "Invalid field mask: no field named \"{raw}\" in Event"
                ));
            };
            fields = match &found.kind {
                Kind::Message(fields) | Kind::List(Kind::Message(fields)) => Some(fields),
                Kind::Map => None,
                _ if at + 1 < path.len() => {
                    return Err(format!(
                        "Invalid field mask: \"{raw}\" goes through a field that has no fields"
                    ));
                }
                _ => None,
            };
        }
        paths.push(path);
    }
    Ok(Some(paths))
}

/// The parts of `value` that `paths` name.
pub(super) fn masked(value: &Value, paths: &[Vec<String>]) -> Value {
    let mut out = Map::new();
    let Value::Object(object) = value else {
        return value.clone();
    };
    for (name, inner) in object {
        let under: Vec<&[String]> = paths
            .iter()
            .filter(|path| path.first() == Some(name))
            .map(|path| &path[1..])
            .collect();
        if under.is_empty() {
            continue;
        }
        if under.iter().any(|rest| rest.is_empty()) {
            out.insert(name.clone(), inner.clone());
            continue;
        }
        let rest: Vec<Vec<String>> = under.into_iter().map(<[String]>::to_vec).collect();
        let kept = match inner {
            Value::Array(items) => {
                Value::Array(items.iter().map(|item| masked(item, &rest)).collect())
            }
            other => masked(other, &rest),
        };
        out.insert(name.clone(), kept);
    }
    Value::Object(out)
}

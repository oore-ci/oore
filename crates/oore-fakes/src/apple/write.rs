//! Reading a request entity and checking it against Apple's schema for the
//! operation, before any rule about state applies.
//!
//! The order of checks follows
//! <https://developer.apple.com/documentation/appstoreconnectapi/parsing-the-error-response-code>:
//! 400 `ENTITY_INVALID` for a body that is not JSON, 422
//! `ENTITY_UNPROCESSABLE` for JSON of the wrong shape, 409 `ENTITY_ERROR…`
//! for the right shape with unacceptable data.

use std::collections::BTreeMap;

use serde_json::{Map, Value};

use super::errors::{
    Outcome, attribute_required, entity, entity_invalid, relationship_invalid,
    relationship_required, unprocessable,
};
use super::spec::{Attribute, Body};
use super::store::Db;

/// A resource a request wants made or changed.
#[derive(Debug, Default)]
pub struct Entity {
    pub attrs: Map<String, Value>,
    pub one: BTreeMap<String, String>,
    pub many: BTreeMap<String, Vec<String>>,
}

impl Entity {
    pub fn str(&self, name: &str) -> Option<&str> {
        self.attrs.get(name).and_then(Value::as_str)
    }

    pub fn bool(&self, name: &str) -> Option<bool> {
        self.attrs.get(name).and_then(Value::as_bool)
    }

    pub fn one(&self, name: &str) -> Option<&str> {
        self.one.get(name).map(String::as_str)
    }
}

/// What a request entity holds.
#[derive(Debug)]
pub enum Payload {
    Entity(Entity),
    /// The body of a `relationships/…` request: the ids it names.
    Linkage(Vec<String>),
}

/// What a write did.
#[derive(Debug)]
pub enum Done {
    Made(&'static str, String),
    Changed(&'static str, String),
    Gone,
}

fn type_matches(value: &Value, attribute: &Attribute) -> bool {
    match attribute.json_type.as_deref() {
        Some("string") => value.is_string(),
        Some("boolean") => value.is_boolean(),
        Some("integer") => value.is_i64() || value.is_u64(),
        Some("number") => value.is_number(),
        Some("array") => value.is_array(),
        Some("object") => value.is_object(),
        _ => true,
    }
}

/// The id of a `{ "type", "id" }` pair of the expected kind.
fn linked(value: &Value, kind: &str, pointer: &str) -> Outcome<String> {
    let (Some(found), Some(id)) = (value["type"].as_str(), value["id"].as_str()) else {
        return Err(
            unprocessable("A resource linkage needs 'type' and 'id'").pointer(pointer.to_string())
        );
    };
    if found != kind {
        return Err(entity(
            "ENTITY_ERROR.RELATIONSHIP.INVALID",
            "The provided entity includes a relationship with an invalid value",
            format!("The relationship expects a resource of type '{kind}', not '{found}'"),
        )
        .pointer(pointer.to_string()));
    }
    Ok(id.to_string())
}

/// Reads `body` as the entity of an operation whose schema is `shape`.
pub fn parse(shape: &Body, body: &[u8], path_id: Option<&str>) -> Outcome<Payload> {
    let document: Value = serde_json::from_slice(body)
        .map_err(|error| entity_invalid(format!("The request body is not valid JSON: {error}")))?;
    let Some(document) = document.as_object() else {
        return Err(unprocessable("The request entity must be a JSON object"));
    };
    if let Some(unknown) = document
        .keys()
        .find(|key| key.as_str() != "data" && key.as_str() != "included")
    {
        return Err(
            unprocessable(format!("Unexpected or invalid value at '{unknown}'."))
                .pointer(format!("/{unknown}")),
        );
    }
    let Some(data) = document.get("data") else {
        return Err(unprocessable("Missing required property 'data'").pointer("/data"));
    };
    match shape.linkage.as_deref() {
        Some("many") => {
            let Some(items) = data.as_array() else {
                return Err(unprocessable("'data' must be an array").pointer("/data"));
            };
            let ids: Outcome<Vec<String>> = items
                .iter()
                .enumerate()
                .map(|(at, item)| linked(item, &shape.kind, &format!("/data/{at}")))
                .collect();
            return Ok(Payload::Linkage(ids?));
        }
        Some(_) => return Ok(Payload::Linkage(vec![linked(data, &shape.kind, "/data")?])),
        None => {}
    }
    let Some(data) = data.as_object() else {
        return Err(unprocessable("'data' must be an object").pointer("/data"));
    };
    if let Some(unknown) = data
        .keys()
        .find(|key| !matches!(key.as_str(), "type" | "id" | "attributes" | "relationships"))
    {
        return Err(
            unprocessable(format!("Unexpected or invalid value at 'data.{unknown}'."))
                .pointer(format!("/data/{unknown}")),
        );
    }
    let Some(kind) = data.get("type").and_then(Value::as_str) else {
        return Err(unprocessable("Missing required property 'data.type'").pointer("/data/type"));
    };
    if kind != shape.kind {
        return Err(entity(
            "ENTITY_ERROR.TYPE.INVALID",
            "The provided entity has an invalid type",
            format!(
                "The given resource type '{kind}' is not valid for this request; expected '{}'",
                shape.kind
            ),
        )
        .pointer("/data/type"));
    }
    if shape.needs_id {
        let Some(id) = data.get("id").and_then(Value::as_str) else {
            return Err(unprocessable("Missing required property 'data.id'").pointer("/data/id"));
        };
        if Some(id) != path_id {
            return Err(entity(
                "ENTITY_ERROR.ID.INVALID",
                "The provided entity id does not match the request",
                format!("The id '{id}' in the request entity is not the id in the path"),
            )
            .pointer("/data/id"));
        }
    }
    let mut entity_read = Entity::default();
    let none = Map::new();
    let attributes = match data.get("attributes") {
        None | Some(Value::Null) => &none,
        Some(Value::Object(attributes)) => attributes,
        Some(_) => {
            return Err(
                unprocessable("'data.attributes' must be an object").pointer("/data/attributes")
            );
        }
    };
    for (name, value) in attributes {
        let Some(attribute) = shape.attributes.get(name) else {
            return Err(entity(
                "ENTITY_ERROR.ATTRIBUTE.UNKNOWN",
                "The provided entity includes an unknown attribute",
                format!(
                    "'{name}' is not an attribute on the resource '{}' that this request accepts",
                    shape.kind
                ),
            )
            .pointer(format!("/data/attributes/{name}")));
        };
        let listed = attribute.allowed.as_ref().is_none_or(|allowed| {
            value
                .as_str()
                .is_none_or(|text| allowed.iter().any(|one| one == text))
        });
        if !value.is_null() && (!type_matches(value, attribute) || !listed) {
            return Err(entity(
                "ENTITY_ERROR.ATTRIBUTE.TYPE",
                "An attribute in the provided entity has the wrong type",
                format!("'{value}' is not a valid value for the attribute '{name}'"),
            )
            .pointer(format!("/data/attributes/{name}")));
        }
        entity_read.attrs.insert(name.clone(), value.clone());
    }
    for name in &shape.required_attributes {
        if entity_read.attrs.get(name).is_none_or(Value::is_null) {
            return Err(attribute_required(name));
        }
    }
    let relationships = match data.get("relationships") {
        None | Some(Value::Null) => &none,
        Some(Value::Object(relationships)) => relationships,
        Some(_) => {
            return Err(unprocessable("'data.relationships' must be an object")
                .pointer("/data/relationships"));
        }
    };
    for (name, value) in relationships {
        let pointer = format!("/data/relationships/{name}");
        let Some(relationship) = shape.relationships.get(name) else {
            return Err(entity(
                "ENTITY_ERROR.RELATIONSHIP.UNKNOWN",
                "The provided entity includes an unknown relationship",
                format!(
                    "'{name}' is not a relationship on the resource '{}' that this request accepts",
                    shape.kind
                ),
            )
            .pointer(pointer));
        };
        let kind = relationship.kind.as_deref().unwrap_or_default();
        let Some(linkage) = value.get("data") else {
            return Err(unprocessable(format!(
                "Missing required property 'data.relationships.{name}.data'"
            ))
            .pointer(format!("{pointer}/data")));
        };
        if relationship.many == Some(true) {
            let Some(items) = linkage.as_array() else {
                return Err(unprocessable(format!(
                    "'data.relationships.{name}.data' must be an array"
                ))
                .pointer(format!("{pointer}/data")));
            };
            let ids: Outcome<Vec<String>> = items
                .iter()
                .map(|item| linked(item, kind, &pointer))
                .collect();
            entity_read.many.insert(name.clone(), ids?);
        } else if !linkage.is_null() {
            entity_read
                .one
                .insert(name.clone(), linked(linkage, kind, &pointer)?);
        }
    }
    for name in &shape.required_relationships {
        let given = entity_read.one.contains_key(name)
            || entity_read
                .many
                .get(name)
                .is_some_and(|ids| !ids.is_empty());
        if !given {
            return Err(relationship_required(name));
        }
    }
    Ok(Payload::Entity(entity_read))
}

/// The resource a relationship names, or Apple's 409 for one that does not
/// exist.
pub fn must<'a>(
    db: &'a Db,
    kind: &str,
    id: &str,
    relationship: &str,
) -> Outcome<&'a super::store::Res> {
    db.get(kind, id).ok_or_else(|| {
        relationship_invalid(
            relationship,
            format!("There is no resource of type '{kind}' with id '{id}'"),
        )
    })
}

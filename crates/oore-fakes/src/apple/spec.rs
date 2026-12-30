//! The parts of Apple's OpenAPI document for the App Store Connect API that
//! the stand-in checks requests against: for each operation it serves, the
//! query parameters Apple accepts (with their allowed values and the largest
//! `limit`) and the shape of the request body; for each kind of resource,
//! its attributes and relationships.
//!
//! `spec.json` is cut from the document Apple publishes at
//! <https://developer.apple.com/sample-code/app-store-connect/app-store-connect-openapi-specification.zip>
//! (version 4.6.1). Nothing in it is written by hand, so a request Oore makes
//! with a filter, field or value Apple does not list is refused here as
//! Apple's documents say it is there.

use std::collections::{BTreeMap, HashMap};
use std::sync::LazyLock;

use serde::Deserialize;

#[derive(Debug, Deserialize)]
pub struct Spec {
    pub ops: HashMap<String, Op>,
    pub types: HashMap<String, Kind>,
    /// The names `fields[kind]` may list.
    pub fields: HashMap<String, Vec<String>>,
    /// Every first path segment Apple's document has under `/v1`, so that a
    /// real path the stand-in does not serve is told apart from a wrong one.
    pub kinds: Vec<String>,
}

/// One operation: a method and a path template such as
/// `GET /v1/apps/{id}/appStoreVersions`.
#[derive(Debug, Deserialize)]
pub struct Op {
    pub params: BTreeMap<String, Param>,
    pub body: Option<Body>,
    #[serde(default)]
    pub list: bool,
    #[serde(default)]
    pub media: Vec<String>,
}

#[derive(Debug, Deserialize)]
pub struct Param {
    /// `array`, `integer`, `boolean`, `string` or, for `fields[kind]`,
    /// `fields`.
    #[serde(rename = "k")]
    pub kind: Option<String>,
    #[serde(rename = "e")]
    pub allowed: Option<Vec<String>>,
    pub max: Option<u64>,
    #[serde(default)]
    pub required: bool,
}

#[derive(Debug, Deserialize)]
pub struct Body {
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(default)]
    pub needs_id: bool,
    /// `one` or `many` where the body is only a relationship's linkage.
    pub linkage: Option<String>,
    #[serde(default)]
    pub attributes: BTreeMap<String, Attribute>,
    #[serde(default)]
    pub required_attributes: Vec<String>,
    #[serde(default)]
    pub relationships: BTreeMap<String, Relationship>,
    #[serde(default)]
    pub required_relationships: Vec<String>,
}

#[derive(Debug, Deserialize)]
pub struct Attribute {
    #[serde(rename = "t")]
    pub json_type: Option<String>,
    #[serde(rename = "e")]
    pub allowed: Option<Vec<String>>,
}

#[derive(Debug, Deserialize)]
pub struct Relationship {
    /// Whether Apple's schema gives the relationship `links`.
    #[serde(default)]
    pub links: bool,
    pub many: Option<bool>,
    #[serde(rename = "type")]
    pub kind: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct Kind {
    pub attributes: BTreeMap<String, Attribute>,
    pub relationships: BTreeMap<String, Relationship>,
}

pub fn spec() -> &'static Spec {
    static SPEC: LazyLock<Spec> = LazyLock::new(|| {
        serde_json::from_str(include_str!("spec.json")).expect("apple/spec.json is valid")
    });
    &SPEC
}

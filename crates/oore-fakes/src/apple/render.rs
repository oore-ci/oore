//! Reading: query parameters, filters, sparse fieldsets, included
//! resources and paging, in Apple's JSON:API shape.
//!
//! Which parameters and values an operation takes comes from Apple's OpenAPI
//! document (see `spec`). An unknown parameter is a 400
//! `PARAMETER_ERROR.ILLEGAL` and a bad value a 400 `PARAMETER_ERROR.INVALID`,
//! as in
//! <https://developer.apple.com/documentation/appstoreconnectapi/parsing-the-error-response-code>
//! and the example in
//! <https://developer.apple.com/documentation/appstoreconnectapi/pinpointing-the-location-of-errors>.

use std::cmp::Ordering;
use std::collections::HashMap;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use serde_json::{Map, Value, json};

use super::errors::{Outcome, not_found, parameter_illegal, parameter_invalid, parameter_required};
use super::spec::{Op, spec};
use super::state::State;
use super::store::{Db, Related, Res, compare_dotted, link};

/// A request as the reader sees it.
pub struct Ask<'a> {
    /// `http://127.0.0.1:<port>`: links in answers point back here.
    pub origin: &'a str,
    pub path: &'a str,
    pub raw_query: &'a str,
    pub query: &'a [(String, String)],
}

impl Ask<'_> {
    fn first(&self, name: &str) -> Option<&str> {
        self.query
            .iter()
            .find(|(known, _)| known == name)
            .map(|(_, value)| value.as_str())
    }

    fn list(&self, name: &str) -> Vec<&str> {
        self.first(name)
            .map(|value| value.split(',').filter(|part| !part.is_empty()).collect())
            .unwrap_or_default()
    }

    fn url(&self) -> String {
        if self.raw_query.is_empty() {
            format!("{}{}", self.origin, self.path)
        } else {
            format!("{}{}?{}", self.origin, self.path, self.raw_query)
        }
    }
}

/// `apps` of `fields[apps]`.
fn bracketed<'a>(name: &'a str, prefix: &str) -> Option<&'a str> {
    name.strip_prefix(prefix)?
        .strip_prefix('[')?
        .strip_suffix(']')
}

/// Checks a request's query against what Apple's document lists for the
/// operation.
pub fn check_query(op: &Op, query: &[(String, String)]) -> Outcome<()> {
    for (name, value) in query {
        let Some(param) = op.params.get(name) else {
            // Paging links carry a cursor; Apple's document does not list it.
            if name == "cursor" && op.list {
                continue;
            }
            // Apple's own example: `filter[emaill]` answers "'emaill' is not
            // a valid filter type".
            if let Some(inner) = bracketed(name, "filter") {
                return Err(parameter_invalid(
                    name,
                    format!("'{inner}' is not a valid filter type"),
                ));
            }
            return Err(parameter_illegal(name));
        };
        let parts = || value.split(',').filter(|part| !part.is_empty());
        match param.kind.as_deref() {
            Some("fields") => {
                let kind = bracketed(name, "fields").unwrap_or_default();
                if let Some(known) = spec().fields.get(kind)
                    && let Some(bad) = parts().find(|part| !known.iter().any(|one| one == part))
                {
                    return Err(parameter_invalid(
                        name,
                        format!("'{bad}' is not a valid field name"),
                    ));
                }
            }
            Some("integer") => {
                let most = param.max.unwrap_or(u64::MAX);
                match value.parse::<u64>() {
                    Ok(number) if (1..=most).contains(&number) => {}
                    Ok(_) if param.max.is_some() => {
                        return Err(parameter_invalid(
                            name,
                            format!(
                                "'{value}' is not a valid value for '{name}': it must be between 1 and {most}"
                            ),
                        ));
                    }
                    _ => {
                        return Err(parameter_invalid(
                            name,
                            format!("'{value}' is not a valid value for '{name}'"),
                        ));
                    }
                }
            }
            Some("boolean") => {
                if value != "true" && value != "false" {
                    return Err(parameter_invalid(
                        name,
                        format!("'{value}' is not a valid value for '{name}'"),
                    ));
                }
            }
            _ => {
                if let Some(allowed) = &param.allowed
                    && let Some(bad) = parts().find(|part| !allowed.iter().any(|one| one == part))
                {
                    let what = match name.as_str() {
                        "include" => "relationship name",
                        "sort" => "sort key",
                        _ => "value",
                    };
                    return Err(parameter_invalid(
                        name,
                        format!("'{bad}' is not a valid {what} for '{name}'"),
                    ));
                }
            }
        }
    }
    for (name, param) in &op.params {
        if param.required && !query.iter().any(|(known, _)| known == name) {
            return Err(parameter_required(name));
        }
    }
    Ok(())
}

/// Percent-encodes a query name or value.
fn encode(text: &str) -> String {
    let mut out = String::new();
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric() || b"-._~".contains(&byte) {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

/// Apple's cursors are base64 of `{"offset":"20"}`. They are opaque: a
/// caller only ever follows `links.next`.
fn cursor(offset: usize) -> String {
    STANDARD.encode(json!({ "offset": offset.to_string() }).to_string())
}

fn offset_of(cursor: &str) -> Option<usize> {
    let bytes = STANDARD.decode(cursor).ok()?;
    let value: Value = serde_json::from_slice(&bytes).ok()?;
    value["offset"].as_str()?.parse().ok()
}

/// Filters whose value Apple matches from the start, not as a whole.
///
/// Not documented. `filter[bundleId]=com.example.app` is widely seen to
/// return `com.example.app.widget` too, which is why clients compare the
/// attribute again themselves.
fn matches_from_start(kind: &str, name: &str) -> bool {
    matches!(
        (kind, name),
        ("apps", "bundleId") | ("bundleIds", "identifier")
    )
}

fn attribute_matches(kind: &str, res: &Res, name: &str, wanted: &[&str]) -> bool {
    match res.attrs.get(name) {
        Some(Value::String(text)) if matches_from_start(kind, name) => {
            wanted.iter().any(|one| text.starts_with(one))
        }
        Some(Value::String(text)) => wanted.contains(&text.as_str()),
        Some(Value::Bool(flag)) => wanted.contains(&flag.to_string().as_str()),
        Some(Value::Number(number)) => wanted.contains(&number.to_string().as_str()),
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(Value::as_str)
            .any(|item| wanted.contains(&item)),
        _ => false,
    }
}

/// How a reader shapes resources for one request.
pub struct View<'a> {
    db: &'a Db,
    ask: &'a Ask<'a>,
    fields: HashMap<&'a str, Vec<&'a str>>,
    include: Vec<&'a str>,
    default_limit: usize,
}

impl<'a> View<'a> {
    pub fn new(state: &'a State, ask: &'a Ask<'a>) -> Self {
        let fields = ask
            .query
            .iter()
            .filter_map(|(name, value)| {
                Some((
                    bracketed(name, "fields")?,
                    value.split(',').filter(|part| !part.is_empty()).collect(),
                ))
            })
            .collect();
        Self {
            db: &state.db,
            ask,
            fields,
            include: ask.list("include"),
            default_limit: state.knobs.default_limit,
        }
    }

    fn matches(&self, kind: &str, res: &Res, name: &str, wanted: &[&str]) -> bool {
        if name == "id" {
            return wanted.contains(&res.id.as_str());
        }
        let through = |relationship: &str, check: &dyn Fn(&str, &Res) -> bool| match self
            .db
            .related(kind, res, relationship)
        {
            Some(Related::One(target, Some(id))) => self
                .db
                .get(target, &id)
                .is_some_and(|other| check(target, other)),
            Some(Related::Many(target, ids)) => ids
                .iter()
                .filter_map(|id| self.db.get(target, id))
                .any(|other| check(target, other)),
            _ => false,
        };
        if let Some((relationship, attribute)) = name.split_once('.') {
            return through(relationship, &|target, other| {
                attribute_matches(target, other, attribute, wanted)
            });
        }
        if link(kind, name).is_some() {
            return through(name, &|_, other| wanted.contains(&other.id.as_str()));
        }
        attribute_matches(kind, res, name, wanted)
    }

    fn exists(&self, kind: &str, res: &Res, name: &str) -> bool {
        match self.db.related(kind, res, name) {
            Some(Related::One(_, id)) => id.is_some(),
            Some(Related::Many(_, ids)) => !ids.is_empty(),
            None => res.attrs.get(name).is_some_and(|value| !value.is_null()),
        }
    }

    fn sort_key(&self, kind: &str, res: &Res, name: &str) -> Value {
        if name == "id" {
            return json!(res.id);
        }
        // `sort=preReleaseVersion` orders builds by their version train.
        if let Some(Related::One(target, Some(id))) = self.db.related(kind, res, name) {
            return self
                .db
                .get(target, &id)
                .and_then(|other| other.attrs.get("version").cloned())
                .unwrap_or(json!(id));
        }
        res.attrs.get(name).cloned().unwrap_or(Value::Null)
    }

    /// One resource. `top` resources carry the linkage of what the request
    /// includes; included ones do not.
    ///
    /// Not documented: that a relationship's `data` is sent only when the
    /// relationship is included. Apple's schema makes `data` optional and
    /// that is what Apple is seen to do.
    fn resource(
        &self,
        kind: &str,
        res: &Res,
        top: bool,
        extra: &mut Vec<(&'static str, String)>,
    ) -> Value {
        let mut out = json!({ "type": kind, "id": res.id });
        let Some(shape) = spec().types.get(kind) else {
            return out;
        };
        let wanted = self.fields.get(kind);
        let listed = |name: &str| wanted.is_none_or(|wanted| wanted.contains(&name));
        let attributes: Map<String, Value> = shape
            .attributes
            .keys()
            .filter(|name| listed(name))
            .map(|name| {
                (
                    name.clone(),
                    res.attrs.get(name).cloned().unwrap_or(Value::Null),
                )
            })
            .collect();
        if !attributes.is_empty() {
            out["attributes"] = Value::Object(attributes);
        }
        let mut relationships = Map::new();
        for (name, relationship) in &shape.relationships {
            if !listed(name) {
                continue;
            }
            let mut entry = Map::new();
            if relationship.links {
                entry.insert(
                    "links".to_string(),
                    json!({
                        "self": format!("{}/v1/{kind}/{}/relationships/{name}", self.ask.origin, res.id),
                        "related": format!("{}/v1/{kind}/{}/{name}", self.ask.origin, res.id),
                    }),
                );
            }
            if top && self.include.contains(&name.as_str()) {
                match self.db.related(kind, res, name) {
                    Some(Related::One(target, id)) => {
                        entry.insert(
                            "data".to_string(),
                            id.as_ref()
                                .map_or(Value::Null, |id| json!({ "type": target, "id": id })),
                        );
                        extra.extend(id.map(|id| (target, id)));
                    }
                    Some(Related::Many(target, ids)) => {
                        let limit = self
                            .ask
                            .first(&format!("limit[{name}]"))
                            .and_then(|limit| limit.parse().ok())
                            .unwrap_or(self.default_limit);
                        entry.insert(
                            "meta".to_string(),
                            json!({ "paging": { "total": ids.len(), "limit": limit } }),
                        );
                        let shown: Vec<String> = ids.into_iter().take(limit).collect();
                        entry.insert(
                            "data".to_string(),
                            shown
                                .iter()
                                .map(|id| json!({ "type": target, "id": id }))
                                .collect(),
                        );
                        extra.extend(shown.into_iter().map(|id| (target, id)));
                    }
                    // A relationship the stand-in keeps nothing for.
                    None if relationship.many == Some(true) => {
                        entry.insert("data".to_string(), json!([]));
                    }
                    None => {
                        entry.insert("data".to_string(), Value::Null);
                    }
                }
            }
            if !entry.is_empty() {
                relationships.insert(name.clone(), Value::Object(entry));
            }
        }
        if !relationships.is_empty() {
            out["relationships"] = Value::Object(relationships);
        }
        out["links"] = json!({ "self": format!("{}/v1/{kind}/{}", self.ask.origin, res.id) });
        out
    }

    fn included(&self, extra: Vec<(&'static str, String)>) -> Option<Value> {
        if self.include.is_empty() {
            return None;
        }
        let mut seen: Vec<(&str, String)> = Vec::new();
        let mut out = Vec::new();
        for (kind, id) in extra {
            if seen.contains(&(kind, id.clone())) {
                continue;
            }
            if let Some(res) = self.db.get(kind, &id) {
                out.push(self.resource(kind, res, false, &mut Vec::new()));
            }
            seen.push((kind, id));
        }
        Some(Value::Array(out))
    }

    /// A document with one resource.
    pub fn one(&self, kind: &str, res: &Res) -> Value {
        let mut extra = Vec::new();
        let mut document = json!({
            "data": self.resource(kind, res, true, &mut extra),
            "links": { "self": self.ask.url() },
        });
        if let Some(included) = self.included(extra) {
            document["included"] = included;
        }
        document
    }

    /// A document for a to-one relationship with nothing on the other side.
    pub fn none(&self) -> Value {
        json!({ "data": null, "links": { "self": self.ask.url() } })
    }

    /// A page of `candidates` after the request's filters and sort.
    pub fn many(&self, kind: &str, candidates: Vec<&Res>, op: &Op) -> Outcome<Value> {
        let mut found: Vec<&Res> = candidates
            .into_iter()
            .filter(|res| res.bool("_unlisted") != Some(true))
            .collect();
        // Not documented: the order of a list without `sort`. App Store
        // versions are seen newest first; everything else is kept in the
        // order it was made.
        if kind == "appStoreVersions" {
            found.reverse();
        }
        for (name, value) in self.ask.query {
            let wanted: Vec<&str> = value.split(',').collect();
            if let Some(filter) = bracketed(name, "filter") {
                found.retain(|res| self.matches(kind, res, filter, &wanted));
            } else if let Some(exists) = bracketed(name, "exists") {
                found.retain(|res| self.exists(kind, res, exists) == (value == "true"));
            }
        }
        for key in self.ask.list("sort").into_iter().rev() {
            let (name, descending) = key
                .strip_prefix('-')
                .map_or((key, false), |name| (name, true));
            found.sort_by(|a, b| {
                let order = compare(&self.sort_key(kind, a, name), &self.sort_key(kind, b, name));
                if descending { order.reverse() } else { order }
            });
        }
        let total = found.len();
        let limit = self
            .ask
            .first("limit")
            .and_then(|limit| limit.parse().ok())
            .unwrap_or(self.default_limit);
        let offset = match self.ask.first("cursor") {
            None => 0,
            Some(given) => offset_of(given).ok_or_else(|| {
                parameter_invalid(
                    "cursor",
                    format!("'{given}' is not a valid cursor for this request"),
                )
            })?,
        };
        let mut extra = Vec::new();
        let data: Vec<Value> = found
            .into_iter()
            .skip(offset)
            .take(limit)
            .map(|res| self.resource(kind, res, true, &mut extra))
            .collect();
        let mut links = json!({ "self": self.ask.url() });
        let mut paging = json!({ "total": total, "limit": limit });
        if offset + limit < total && op.list {
            let next = cursor(offset + limit);
            let mut pairs: Vec<String> = self
                .ask
                .query
                .iter()
                .filter(|(name, _)| name != "cursor" && name != "limit")
                .map(|(name, value)| format!("{}={}", encode(name), encode(value)))
                .collect();
            pairs.push(format!("cursor={}", encode(&next)));
            pairs.push(format!("limit={limit}"));
            links["next"] = json!(format!(
                "{}{}?{}",
                self.ask.origin,
                self.ask.path,
                pairs.join("&")
            ));
            paging["nextCursor"] = json!(next);
        }
        let mut document = json!({ "data": data, "links": links, "meta": { "paging": paging } });
        if let Some(included) = self.included(extra) {
            document["included"] = included;
        }
        Ok(document)
    }
}

/// Orders sort keys: numbers and dotted numbers by value, text by letter.
fn compare(a: &Value, b: &Value) -> Ordering {
    match (a, b) {
        (Value::String(a), Value::String(b)) => {
            let dotted = |text: &str| {
                !text.is_empty()
                    && text
                        .bytes()
                        .all(|byte| byte.is_ascii_digit() || byte == b'.')
            };
            if dotted(a) && dotted(b) {
                compare_dotted(a, b)
            } else {
                a.cmp(b)
            }
        }
        (Value::Number(a), Value::Number(b)) => a
            .as_f64()
            .partial_cmp(&b.as_f64())
            .unwrap_or(Ordering::Equal),
        (Value::Bool(a), Value::Bool(b)) => a.cmp(b),
        (Value::Null, Value::Null) => Ordering::Equal,
        (Value::Null, _) => Ordering::Less,
        (_, Value::Null) => Ordering::Greater,
        _ => Ordering::Equal,
    }
}

/// What a GET path names after the resource.
pub enum Tail<'a> {
    None,
    /// `/v1/builds/{id}/app`
    Related(&'a str),
    /// `/v1/appStoreVersions/{id}/relationships/build`
    Linkage(&'a str),
}

/// Answers a GET for resources.
pub fn get(
    state: &State,
    ask: &Ask,
    op: &Op,
    kind: &str,
    id: Option<&str>,
    tail: Tail,
) -> Outcome<Value> {
    let view = View::new(state, ask);
    let db = &state.db;
    let Some(id) = id else {
        return view.many(kind, db.all(kind).iter().collect(), op);
    };
    let res = db.get(kind, id).ok_or_else(|| not_found(kind, id))?;
    let name = match tail {
        Tail::None => return Ok(view.one(kind, res)),
        Tail::Related(name) | Tail::Linkage(name) => name,
    };
    let related = db.related(kind, res, name).ok_or_else(|| {
        super::errors::not_covered(&format!("The relationship '{name}' of {kind}"))
    })?;
    if matches!(tail, Tail::Linkage(_)) {
        let data = match related {
            Related::One(target, id) => {
                id.map_or(Value::Null, |id| json!({ "type": target, "id": id }))
            }
            Related::Many(target, ids) => ids
                .iter()
                .map(|id| json!({ "type": target, "id": id }))
                .collect(),
        };
        return Ok(json!({
            "data": data,
            "links": {
                "self": ask.url(),
                "related": format!("{}/v1/{kind}/{id}/{name}", ask.origin),
            },
        }));
    }
    match related {
        Related::One(target, Some(other)) => match db.get(target, &other) {
            Some(other) => Ok(view.one(target, other)),
            None => Err(not_found(target, &other)),
        },
        Related::One(target, None) if state.knobs.missing_to_one_is_404 => {
            Err(not_found(target, &format!("the {name} of {kind} {id}")))
        }
        Related::One(..) => Ok(view.none()),
        Related::Many(target, ids) => {
            let found = ids.iter().filter_map(|id| db.get(target, id)).collect();
            view.many(target, found, op)
        }
    }
}

//! Screenshots of a version's localization:
//! <https://developer.apple.com/documentation/appstoreconnectapi/uploading-assets-to-app-store-connect>.
//!
//! A screenshot is reserved with its name and size, its parts are sent to
//! the addresses in `uploadOperations`, and it is committed with
//! `uploaded: true` and the MD5 checksum of the file. Apple then processes
//! it: `assetDeliveryState` goes from `AWAITING_UPLOAD` over
//! `UPLOAD_COMPLETE` to `COMPLETE` or `FAILED`.
//!
//! Not documented: how long processing takes, what Apple answers for a
//! commit before every part arrived, and whether a new version's copied
//! screenshots keep `sourceFileChecksum` (fastlane skips a file whose
//! checksum is there, so it seems they do).

use axum::body::Bytes;
use axum::extract::{Path, State as Held};
use axum::http::{HeaderMap, StatusCode};
use md5::{Digest, Md5};
use serde_json::{Value, json};

use crate::common::header_text;

use super::Core;
use super::errors::{Outcome, attribute_invalid, entity, relationship_invalid, state as locked};
use super::release::{editable, version_of};
use super::state::State;
use super::store::{Db, Res, res};
use super::write::{Done, Entity, must};

/// "You can upload up to 10 screenshots per device size."
/// <https://developer.apple.com/help/app-store-connect/reference/app-information/screenshot-specifications/>
const MOST_IN_A_SET: usize = 10;
/// The parts a file is cut into. Small, so that a test's file has several.
const PART_BYTES: usize = 1024;
const PROCESSING_SECS: i64 = 5;

const SETS: &str = "appScreenshotSets";
const SHOTS: &str = "appScreenshots";
const LOCALIZATIONS: &str = "appStoreVersionLocalizations";

fn of_set<'a>(db: &'a Db, set: &'a str) -> impl Iterator<Item = &'a Res> {
    db.all(SHOTS)
        .iter()
        .filter(move |shot| shot.one("appScreenshotSet") == Some(set))
}

fn sets_of<'a>(db: &'a Db, localization: &'a str) -> impl Iterator<Item = &'a Res> {
    db.all(SETS)
        .iter()
        .filter(move |set| set.one("appStoreVersionLocalization") == Some(localization))
}

/// Screenshots change only while the version can be edited.
fn check_editable(db: &Db, localization: &str) -> Outcome<()> {
    let state = version_of(db, LOCALIZATIONS, localization)
        .map(|version| version.text("appVersionState"))
        .unwrap_or_default();
    if editable(&state) {
        return Ok(());
    }
    Err(locked(format!(
        "Screenshots of a version in state {state} can not be changed."
    )))
}

fn check_set_editable(db: &Db, set: &str) -> Outcome<()> {
    let localization = db
        .get(SETS, set)
        .and_then(|set| set.one("appStoreVersionLocalization"))
        .unwrap_or_default();
    check_editable(db, localization)
}

pub fn create_set(state: &mut State, entity: &Entity) -> Outcome<Done> {
    let db = &mut state.db;
    let localization = entity
        .one("appStoreVersionLocalization")
        .unwrap_or_default()
        .to_string();
    must(
        db,
        LOCALIZATIONS,
        &localization,
        "appStoreVersionLocalization",
    )?;
    check_editable(db, &localization)?;
    let display = entity.str("screenshotDisplayType").unwrap_or_default();
    if sets_of(db, &localization).any(|set| set.is("screenshotDisplayType", display)) {
        return Err(relationship_invalid(
            "appStoreVersionLocalization",
            format!("The localization already has a screenshot set for {display}."),
        ));
    }
    let id = db.uuid();
    let mut made = res(id.clone(), json!({ "screenshotDisplayType": display }));
    made.one
        .insert("appStoreVersionLocalization".to_string(), localization);
    db.insert(SETS, made);
    Ok(Done::Made(SETS, id))
}

pub fn delete_set(state: &mut State, id: &str) -> Outcome<Done> {
    check_set_editable(&state.db, id)?;
    let shots: Vec<String> = of_set(&state.db, id).map(|shot| shot.id.clone()).collect();
    for shot in shots {
        state.db.remove(SHOTS, &shot);
    }
    state.db.remove(SETS, id);
    Ok(Done::Gone)
}

/// Puts the screenshots of a set in the order given.
///
/// Not documented: what Apple does with a list that leaves some out. Refused
/// here, so a client cannot rely on it.
pub fn reorder(state: &mut State, id: &str, order: &[String]) -> Outcome<Done> {
    check_set_editable(&state.db, id)?;
    let mut had: Vec<&String> = of_set(&state.db, id).map(|shot| &shot.id).collect();
    let mut named: Vec<&String> = order.iter().collect();
    had.sort();
    named.sort();
    if had != named {
        return Err(relationship_invalid(
            "appScreenshots",
            "The list must name every screenshot of the set.",
        ));
    }
    for shot in order {
        let moved = state.db.remove(SHOTS, shot).expect("checked");
        state.db.insert(SHOTS, moved);
    }
    Ok(Done::Gone)
}

fn delivery(state: &str, reason: Option<&str>) -> Value {
    let errors: Vec<Value> = reason
        .map(|reason| json!({ "code": "IMAGE_INCORRECT", "description": reason }))
        .into_iter()
        .collect();
    json!({ "errors": errors, "warnings": [], "state": state })
}

pub fn create(state: &mut State, entity: &Entity) -> Outcome<Done> {
    let origin = state.origin.clone();
    let db = &mut state.db;
    let set = entity
        .one("appScreenshotSet")
        .unwrap_or_default()
        .to_string();
    must(db, SETS, &set, "appScreenshotSet")?;
    check_set_editable(db, &set)?;
    if of_set(db, &set).count() >= MOST_IN_A_SET {
        return Err(relationship_invalid(
            "appScreenshotSet",
            format!("The screenshot set already has {MOST_IN_A_SET} screenshots."),
        ));
    }
    let size = entity
        .attrs
        .get("fileSize")
        .and_then(Value::as_u64)
        .unwrap_or(0) as usize;
    if size == 0 {
        return Err(attribute_invalid(
            "fileSize",
            "The file size must be more than 0.",
        ));
    }
    let id = db.uuid();
    let operations: Vec<Value> = (0..size.div_ceil(PART_BYTES))
        .map(|part| {
            let offset = part * PART_BYTES;
            json!({
                "method": "PUT",
                "url": format!("{origin}/stand-in/screenshots/{id}/{offset}"),
                "length": PART_BYTES.min(size - offset),
                "offset": offset,
                "requestHeaders": [{ "name": "Content-Type", "value": "image/png" }],
            })
        })
        .collect();
    let mut made = res(
        id.clone(),
        json!({
            "fileSize": size,
            "fileName": entity.str("fileName"),
            "sourceFileChecksum": null,
            "uploadOperations": operations,
            "assetDeliveryState": delivery("AWAITING_UPLOAD", None),
        }),
    );
    made.one.insert("appScreenshotSet".to_string(), set);
    db.insert(SHOTS, made);
    Ok(Done::Made(SHOTS, id))
}

/// One part of a file, sent to its address in `uploadOperations`. The
/// address needs no token: it stands for Apple's separate upload hosts,
/// which must not be given the API's.
pub(crate) async fn receive(
    Held(core): Held<Core>,
    Path((id, offset)): Path<(String, usize)>,
    headers: HeaderMap,
    body: Bytes,
) -> StatusCode {
    let mut state = core.state.lock().unwrap();
    let wanted = state.db.get(SHOTS, &id).and_then(|shot| {
        shot.attrs["uploadOperations"]
            .as_array()?
            .iter()
            .find(|operation| operation["offset"] == offset)
            .and_then(|operation| operation["length"].as_u64())
    });
    if wanted != Some(body.len() as u64)
        || headers.contains_key("authorization")
        || header_text(&headers, "content-type").as_deref() != Some("image/png")
    {
        return StatusCode::BAD_REQUEST;
    }
    state
        .parts
        .entry(id)
        .or_default()
        .insert(offset, body.to_vec());
    StatusCode::OK
}

pub fn update(state: &mut State, now: i64, id: &str, change: &Entity) -> Outcome<Done> {
    let set = state
        .db
        .get(SHOTS, id)
        .map(|shot| shot.one("appScreenshotSet").unwrap_or_default().to_string())
        .expect("checked");
    check_set_editable(&state.db, &set)?;
    let file: Vec<u8> = state
        .parts
        .get(id)
        .map(|parts| parts.values().flatten().copied().collect())
        .unwrap_or_default();
    let shot = state.db.get_mut(SHOTS, id).expect("checked");
    if let Some(checksum) = change.str("sourceFileChecksum") {
        shot.set("sourceFileChecksum", checksum);
    }
    if change.bool("uploaded") == Some(true) {
        if file.len() as i64 != shot.int("fileSize") {
            return Err(entity(
                "ENTITY_ERROR.ATTRIBUTE.INVALID",
                "An attribute value is invalid.",
                "The screenshot can not be committed before every part is uploaded.",
            ));
        }
        shot.set("_md5", hex::encode(Md5::digest(&file)));
        shot.set("_committedAt", now);
        shot.set("uploadOperations", Value::Null);
        shot.set("assetDeliveryState", delivery("UPLOAD_COMPLETE", None));
    }
    Ok(Done::Changed(SHOTS, id.to_string()))
}

pub fn delete(state: &mut State, id: &str) -> Outcome<Done> {
    let set = state
        .db
        .get(SHOTS, id)
        .and_then(|shot| shot.one("appScreenshotSet"))
        .unwrap_or_default();
    check_set_editable(&state.db, set)?;
    state.db.remove(SHOTS, id);
    state.parts.remove(id);
    Ok(Done::Gone)
}

/// Finishes the processing of screenshots committed a while ago.
pub fn tick(state: &mut State, now: i64) {
    for shot in state.db.each_mut(SHOTS) {
        let committed = shot.attrs.get("_committedAt").and_then(Value::as_i64);
        if shot.attrs["assetDeliveryState"]["state"] != "UPLOAD_COMPLETE"
            || committed.is_none_or(|at| now - at < PROCESSING_SECS)
        {
            continue;
        }
        let planted = state.bad_screenshots.get(&shot.text("fileName"));
        let reason = if shot.text("sourceFileChecksum") != shot.text("_md5") {
            Some("The checksum does not match the file.")
        } else {
            planted.map(String::as_str)
        };
        let done = if reason.is_some() {
            "FAILED"
        } else {
            "COMPLETE"
        };
        shot.set("assetDeliveryState", delivery(done, reason));
    }
}

/// A new version starts with the screenshots of the one before it.
pub fn carry_over(db: &mut Db, from: &str, to: &str) {
    let sets: Vec<Res> = sets_of(db, from).cloned().collect();
    for set in sets {
        let shots: Vec<Res> = of_set(db, &set.id).cloned().collect();
        let set_id = db.uuid();
        let mut copy = Res {
            id: set_id.clone(),
            ..set
        };
        copy.one
            .insert("appStoreVersionLocalization".to_string(), to.to_string());
        db.insert(SETS, copy);
        for shot in shots {
            let mut copy = Res {
                id: db.uuid(),
                ..shot
            };
            copy.one
                .insert("appScreenshotSet".to_string(), set_id.clone());
            db.insert(SHOTS, copy);
        }
    }
}

/// The localization's screenshots Apple has not finished with.
pub fn unfinished(db: &Db, localization: &str) -> Vec<String> {
    sets_of(db, localization)
        .flat_map(|set| of_set(db, &set.id))
        .filter(|shot| shot.attrs["assetDeliveryState"]["state"] != "COMPLETE")
        .map(|shot| shot.id.clone())
        .collect()
}

pub fn shown(db: &Db, version: &str, locale: &str, display: &str) -> Vec<(String, String)> {
    db.all(LOCALIZATIONS)
        .iter()
        .filter(|one| one.one("appStoreVersion") == Some(version) && one.is("locale", locale))
        .flat_map(|localization| sets_of(db, &localization.id))
        .filter(|set| set.is("screenshotDisplayType", display))
        .flat_map(|set| of_set(db, &set.id))
        .map(|shot| {
            let state = shot.attrs["assetDeliveryState"]["state"]
                .as_str()
                .unwrap_or_default();
            (shot.text("fileName"), state.to_string())
        })
        .collect()
}

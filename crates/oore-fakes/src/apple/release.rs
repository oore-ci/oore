//! App Store versions, their listing, review submissions and phased
//! releases: <https://developer.apple.com/documentation/appstoreconnectapi/app-store-versions>,
//! <https://developer.apple.com/documentation/appstoreconnectapi/review-submissions>,
//! <https://developer.apple.com/documentation/appstoreconnectapi/app-store-version-phased-releases>.
//!
//! The API reference gives the shapes and the 409 answers without saying
//! when each 409 happens. The rules here come from App Store Connect Help:
//! which statuses a version passes through and in which it can be edited
//! (<https://developer.apple.com/help/app-store-connect/reference/app-and-submission-statuses>),
//! how a version is submitted
//! (<https://developer.apple.com/help/app-store-connect/manage-submissions-to-app-review/submit-an-app>),
//! and how a phased release runs
//! (<https://developer.apple.com/help/app-store-connect/update-your-app/release-a-version-update-in-phases>).
//! Error texts are the ones Apple is seen to send, where known.

use std::cmp::Ordering;
use std::collections::BTreeMap;

use serde_json::{Value, json};

use super::errors::{
    Outcome, Problem, attribute_duplicate, attribute_invalid, attribute_locked,
    relationship_invalid, state as state_error,
};
use super::state::State;
use super::store::{Db, Res, compare_dotted, date, dotted, res, seconds};
use super::write::{Done, Entity, must};

const DAY_SECS: i64 = 24 * 3600;
/// "Day 1: 1%, 2: 2%, 3: 5%, 4: 10%, 5: 20%, 6: 50%, 7: 100%".
const PHASED_DAYS: i64 = 7;
/// "You can pause the phased release … for a total of up to 30 days."
const LONGEST_PAUSE_SECS: i64 = 30 * DAY_SECS;

/// Statuses in which the developer can change a version: it has not been
/// submitted, or it came back.
const EDITABLE: [&str; 6] = [
    "PREPARE_FOR_SUBMISSION",
    "READY_FOR_REVIEW",
    "DEVELOPER_REJECTED",
    "REJECTED",
    "METADATA_REJECTED",
    "INVALID_BINARY",
];
/// Statuses of a version that reached the store.
const RELEASED: [&str; 2] = ["READY_FOR_DISTRIBUTION", "REPLACED_WITH_NEW_VERSION"];

/// What App Review decided about a submission.
#[derive(Debug, Clone)]
pub enum Review {
    Approve,
    /// The app is rejected: its version becomes `REJECTED`.
    Reject {
        reasons: Vec<String>,
    },
    /// Only the metadata is rejected: `METADATA_REJECTED`.
    RejectMetadata {
        reasons: Vec<String>,
    },
}

pub fn editable(state: &str) -> bool {
    EDITABLE.contains(&state)
}

fn released(state: &str) -> bool {
    RELEASED.contains(&state)
}

/// `appStoreState` is the older name of `appVersionState`, with two values
/// spelled differently.
fn older_name(state: &str) -> &str {
    match state {
        "READY_FOR_DISTRIBUTION" => "READY_FOR_SALE",
        "PROCESSING_FOR_DISTRIBUTION" => "PROCESSING_FOR_APP_STORE",
        other => other,
    }
}

pub fn set_version_state(db: &mut Db, version_id: &str, state: &str) {
    if let Some(version) = db.get_mut("appStoreVersions", version_id) {
        version.set("appVersionState", state);
        version.set("appStoreState", older_name(state));
    }
}

fn version_state(db: &Db, version_id: &str) -> String {
    db.get("appStoreVersions", version_id)
        .map(|version| version.text("appVersionState"))
        .unwrap_or_default()
}

fn same_line(version: &Res, app: &str, platform: &str) -> bool {
    version.one("app") == Some(app) && version.is("platform", platform)
}

fn ever_released(db: &Db, app: &str, platform: &str) -> bool {
    db.find("appStoreVersions", |version| {
        same_line(version, app, platform) && released(&version.text("appVersionState"))
    })
    .is_some()
}

/// A version string must be new for the app and above the released one.
///
/// Not documented: the codes and texts. "The version number has been
/// previously used." and "You cannot create a new version of the App in the
/// current state." are what Apple is seen to answer.
fn check_version_string(
    db: &Db,
    app: &str,
    platform: &str,
    version: &str,
    own_id: Option<&str>,
) -> Outcome<()> {
    if dotted(version).is_none() {
        return Err(attribute_invalid(
            "versionString",
            "The version number must be a period-separated list of at most three non-negative integers.",
        ));
    }
    let taken = db.find("appStoreVersions", |other| {
        same_line(other, app, platform)
            && Some(other.id.as_str()) != own_id
            && compare_dotted(&other.text("versionString"), version) == Ordering::Equal
    });
    if taken.is_some() {
        return Err(attribute_duplicate(
            "versionString",
            "The version number has been previously used.",
        ));
    }
    let highest = db
        .all("appStoreVersions")
        .iter()
        .filter(|other| same_line(other, app, platform) && released(&other.text("appVersionState")))
        .map(|other| other.text("versionString"))
        .max_by(|a, b| compare_dotted(a, b));
    if let Some(highest) = highest
        && compare_dotted(version, &highest) != Ordering::Greater
    {
        return Err(attribute_invalid(
            "versionString",
            format!(
                "The version number must be higher than the previously approved version [{highest}]."
            ),
        ));
    }
    Ok(())
}

/// A release date must lie ahead, on the hour. App Store Connect offers
/// whole hours only.
fn check_release_date(value: &str, now: i64) -> Outcome<()> {
    let Some(at) = seconds(value) else {
        return Err(attribute_invalid(
            "earliestReleaseDate",
            format!("'{value}' is not a valid date-time"),
        ));
    };
    if at <= now || at % 3600 != 0 {
        return Err(attribute_invalid(
            "earliestReleaseDate",
            "The earliest release date must be in the future and at the start of an hour.",
        ));
    }
    Ok(())
}

pub fn create_version(state: &mut State, now: i64, entity: &Entity) -> Outcome<Done> {
    let db = &mut state.db;
    let app = entity.one("app").unwrap_or_default().to_string();
    must(db, "apps", &app, "app")?;
    let platform = entity.str("platform").unwrap_or("IOS").to_string();
    let version = entity.str("versionString").unwrap_or_default().to_string();
    // "You can only have one version of an app in progress per platform."
    let in_flight = db.find("appStoreVersions", |other| {
        same_line(other, &app, &platform) && !released(&other.text("appVersionState"))
    });
    if in_flight.is_some() {
        return Err(relationship_invalid(
            "app",
            "You cannot create a new version of the App in the current state.",
        ));
    }
    check_version_string(db, &app, &platform, &version, None)?;
    if let Some(date) = entity.str("earliestReleaseDate") {
        check_release_date(date, now)?;
    }
    let previous = db
        .all("appStoreVersions")
        .iter()
        .rfind(|other| same_line(other, &app, &platform))
        .cloned();
    let id = db.uuid();
    let mut made = res(
        id.clone(),
        json!({
            "platform": platform,
            "versionString": version,
            "copyright": entity.str("copyright").or(previous.as_ref().and_then(|v| v.str("copyright"))),
            "reviewType": entity.str("reviewType").unwrap_or("APP_STORE"),
            "releaseType": entity.str("releaseType").unwrap_or("AFTER_APPROVAL"),
            "earliestReleaseDate": entity.str("earliestReleaseDate"),
            "downloadable": true,
            "createdDate": date(now),
        }),
    );
    made.one.insert("app".to_string(), app.clone());
    db.insert("appStoreVersions", made);
    set_version_state(db, &id, "PREPARE_FOR_SUBMISSION");
    // A new version starts with the listing and review details of the one
    // before it, without "What's New".
    let carried: Vec<Res> = previous
        .iter()
        .flat_map(|previous| {
            db.all("appStoreVersionLocalizations")
                .iter()
                .filter(|l| l.one("appStoreVersion") == Some(previous.id.as_str()))
                .cloned()
                .collect::<Vec<_>>()
        })
        .collect();
    if carried.is_empty() {
        let locale = db
            .get("apps", &app)
            .map(|app| app.text("primaryLocale"))
            .unwrap_or_default();
        add_localization(db, &id, json!({ "locale": locale }));
    }
    for old in carried {
        let mut attrs = Value::Object(old.attrs);
        attrs["whatsNew"] = Value::Null;
        let localization = add_localization(db, &id, attrs);
        super::screenshots::carry_over(db, &old.id, &localization);
    }
    let detail = previous
        .as_ref()
        .and_then(|previous| db.pointing("appStoreReviewDetails", "appStoreVersion", &previous.id))
        .cloned();
    if let Some(detail) = detail {
        let new_id = db.uuid();
        let mut copy = res(new_id, Value::Object(detail.attrs));
        copy.one.insert("appStoreVersion".to_string(), id.clone());
        db.insert("appStoreReviewDetails", copy);
    }
    if let Some(build) = entity.one("build") {
        attach_build(db, &id, build)?;
    }
    Ok(Done::Made("appStoreVersions", id))
}

pub fn add_localization(db: &mut Db, version_id: &str, attrs: Value) -> String {
    let id = db.uuid();
    let mut made = res(id, attrs);
    made.one
        .insert("appStoreVersion".to_string(), version_id.to_string());
    db.insert("appStoreVersionLocalizations", made)
}

pub fn update_version(state: &mut State, now: i64, id: &str, entity: &Entity) -> Outcome<Done> {
    let db = &mut state.db;
    let version = db.get("appStoreVersions", id).cloned().expect("checked");
    let current = version.text("appVersionState");
    // When to release can still be chosen while the version waits for
    // review or for the developer; the rest only while it is editable.
    let waiting = matches!(
        current.as_str(),
        "WAITING_FOR_REVIEW" | "IN_REVIEW" | "PENDING_DEVELOPER_RELEASE" | "PENDING_APPLE_RELEASE"
    );
    for name in entity.attrs.keys() {
        let timing = matches!(name.as_str(), "releaseType" | "earliestReleaseDate");
        if !(editable(&current) || (timing && waiting)) {
            return Err(attribute_locked(name));
        }
    }
    if let Some(new) = entity.str("versionString")
        && new != version.text("versionString")
    {
        check_version_string(
            db,
            version.one("app").unwrap_or_default(),
            &version.text("platform"),
            new,
            Some(id),
        )?;
    }
    if let Some(date) = entity.str("earliestReleaseDate") {
        check_release_date(date, now)?;
    }
    let release_type = entity
        .str("releaseType")
        .map_or_else(|| version.text("releaseType"), str::to_string);
    let dated = match entity.attrs.get("earliestReleaseDate") {
        Some(given) => !given.is_null(),
        None => version.str("earliestReleaseDate").is_some(),
    };
    if release_type == "SCHEDULED" && !dated {
        return Err(attribute_invalid(
            "earliestReleaseDate",
            "A scheduled release needs an earliest release date.",
        ));
    }
    if let Some(build) = entity.one("build") {
        attach_build(db, id, build)?;
    }
    let version = db.get_mut("appStoreVersions", id).expect("checked");
    for (name, value) in &entity.attrs {
        version.set(name, value.clone());
    }
    if release_type != "SCHEDULED" {
        version.set("earliestReleaseDate", Value::Null);
    }
    Ok(Done::Changed("appStoreVersions", id.to_string()))
}

/// Selects the build a version ships. The build must be processed, belong
/// to the same app and version, and not be another version's build.
///
/// Not documented: the text. Apple is seen to answer "The specified
/// pre-release build could not be added."
pub fn attach_build(db: &mut Db, version_id: &str, build_id: &str) -> Outcome<()> {
    let version = db.get("appStoreVersions", version_id).expect("checked");
    if !editable(&version.text("appVersionState")) {
        return Err(state_error(format!(
            "The build of a version in state {} can not be changed.",
            version.text("appVersionState")
        ))
        .pointer("/data/relationships/build"));
    }
    let build = must(db, "builds", build_id, "build")?;
    let train = build
        .one("preReleaseVersion")
        .and_then(|id| db.get("preReleaseVersions", id))
        .map(|train| train.text("version"))
        .unwrap_or_default();
    let usable = build.one("app") == version.one("app")
        && build.is("processingState", "VALID")
        && build.bool("expired") != Some(true)
        && compare_dotted(&train, &version.text("versionString")) == Ordering::Equal;
    let elsewhere = db.find("appStoreVersions", |other| {
        other.id != version_id && other.one("build") == Some(build_id)
    });
    if !usable || elsewhere.is_some() {
        return Err(relationship_invalid(
            "build",
            "The specified pre-release build could not be added.",
        ));
    }
    let version = db.get_mut("appStoreVersions", version_id).expect("checked");
    version
        .one
        .insert("build".to_string(), build_id.to_string());
    Ok(())
}

pub fn delete_version(state: &mut State, id: &str) -> Outcome<Done> {
    let db = &mut state.db;
    let current = version_state(db, id);
    if !editable(&current) || in_open_submission(db, id) {
        return Err(state_error(format!(
            "An App Store version in state {current} can not be deleted."
        )));
    }
    for kind in [
        "appStoreVersionLocalizations",
        "appStoreReviewDetails",
        "appStoreVersionPhasedReleases",
    ] {
        for child in db.ids(kind, |child| child.one("appStoreVersion") == Some(id)) {
            db.remove(kind, &child);
        }
    }
    db.remove("appStoreVersions", id);
    Ok(Done::Gone)
}

/// The lengths App Store Connect allows, from
/// <https://developer.apple.com/help/app-store-connect/reference/platform-version-information>.
const LISTING_LIMITS: [(&str, usize); 4] = [
    ("description", 4000),
    ("keywords", 100),
    ("promotionalText", 170),
    ("whatsNew", 4000),
];

fn check_listing(db: &Db, version: &Res, entity: &Entity, creating: bool) -> Outcome<()> {
    let current = version.text("appVersionState");
    for (name, value) in &entity.attrs {
        // "Promotional text … can be updated at any time without having to
        // submit a new version."
        let always = name == "promotionalText" || (creating && name == "locale");
        if !always && !editable(&current) {
            return Err(attribute_locked(name));
        }
        let Some(text) = value.as_str() else { continue };
        if let Some((_, most)) = LISTING_LIMITS.iter().find(|(limited, _)| limited == name)
            && text.chars().count() > *most
        {
            return Err(attribute_invalid(
                name,
                format!("The attribute '{name}' can be at most {most} characters long."),
            ));
        }
        if name.ends_with("Url")
            && !text.is_empty()
            && !(text.starts_with("https://") || text.starts_with("http://"))
        {
            return Err(attribute_invalid(
                name,
                format!("The attribute '{name}' must be a valid URL."),
            ));
        }
    }
    // The first version of an app has nothing new to describe.
    //
    // Not documented in the API reference: Apple is seen to refuse it with
    // "The attribute 'whatsNew' can not be modified."
    let first = !ever_released(
        db,
        version.one("app").unwrap_or_default(),
        &version.text("platform"),
    );
    if first && entity.str("whatsNew").is_some_and(|text| !text.is_empty()) {
        return Err(attribute_locked("whatsNew"));
    }
    Ok(())
}

pub fn create_localization(state: &mut State, entity: &Entity) -> Outcome<Done> {
    let db = &mut state.db;
    let version_id = entity
        .one("appStoreVersion")
        .unwrap_or_default()
        .to_string();
    let version = must(db, "appStoreVersions", &version_id, "appStoreVersion")?.clone();
    if !editable(&version.text("appVersionState")) {
        return Err(state_error(format!(
            "A localization can not be added to a version in state {}.",
            version.text("appVersionState")
        )));
    }
    check_listing(db, &version, entity, true)?;
    let locale = entity.str("locale").unwrap_or_default();
    let taken = db.find("appStoreVersionLocalizations", |other| {
        other.one("appStoreVersion") == Some(version_id.as_str()) && other.is("locale", locale)
    });
    if taken.is_some() {
        return Err(attribute_duplicate(
            "locale",
            format!("The version already has a localization for '{locale}'."),
        ));
    }
    let id = add_localization(db, &version_id, Value::Object(entity.attrs.clone()));
    Ok(Done::Made("appStoreVersionLocalizations", id))
}

pub fn version_of<'a>(db: &'a Db, kind: &str, id: &str) -> Option<&'a Res> {
    let child = db.get(kind, id)?;
    db.get("appStoreVersions", child.one("appStoreVersion")?)
}

pub fn update_localization(state: &mut State, id: &str, entity: &Entity) -> Outcome<Done> {
    let db = &mut state.db;
    let version = version_of(db, "appStoreVersionLocalizations", id)
        .cloned()
        .expect("a localization has a version");
    check_listing(db, &version, entity, false)?;
    let localization = db
        .get_mut("appStoreVersionLocalizations", id)
        .expect("checked");
    for (name, value) in &entity.attrs {
        localization.set(name, value.clone());
    }
    Ok(Done::Changed(
        "appStoreVersionLocalizations",
        id.to_string(),
    ))
}

pub fn delete_localization(state: &mut State, id: &str) -> Outcome<Done> {
    let db = &mut state.db;
    let current = version_of(db, "appStoreVersionLocalizations", id)
        .map(|version| version.text("appVersionState"))
        .unwrap_or_default();
    if !editable(&current) {
        return Err(state_error(format!(
            "A localization of a version in state {current} can not be deleted."
        )));
    }
    db.remove("appStoreVersionLocalizations", id);
    Ok(Done::Gone)
}

pub fn create_review_detail(state: &mut State, entity: &Entity) -> Outcome<Done> {
    let db = &mut state.db;
    let version_id = entity
        .one("appStoreVersion")
        .unwrap_or_default()
        .to_string();
    must(db, "appStoreVersions", &version_id, "appStoreVersion")?;
    if db
        .pointing("appStoreReviewDetails", "appStoreVersion", &version_id)
        .is_some()
    {
        return Err(relationship_invalid(
            "appStoreVersion",
            "The App Store version already has App Review details.",
        ));
    }
    let id = db.uuid();
    let mut made = res(id.clone(), Value::Object(entity.attrs.clone()));
    made.one.insert("appStoreVersion".to_string(), version_id);
    db.insert("appStoreReviewDetails", made);
    Ok(Done::Made("appStoreReviewDetails", id))
}

pub fn update_review_detail(state: &mut State, id: &str, entity: &Entity) -> Outcome<Done> {
    let detail = state
        .db
        .get_mut("appStoreReviewDetails", id)
        .expect("checked");
    for (name, value) in &entity.attrs {
        detail.set(name, value.clone());
    }
    Ok(Done::Changed("appStoreReviewDetails", id.to_string()))
}

pub fn update_age_rating(state: &mut State, id: &str, entity: &Entity) -> Outcome<Done> {
    let declaration = state
        .db
        .get_mut("ageRatingDeclarations", id)
        .expect("checked");
    for (name, value) in &entity.attrs {
        declaration.set(name, value.clone());
    }
    Ok(Done::Changed("ageRatingDeclarations", id.to_string()))
}

/// Turns phased release on for a version that is not out yet. It stays
/// `INACTIVE` until the version is released.
///
/// Not documented: what Apple answers for a second phased release or for a
/// version already on the store.
pub fn create_phased(state: &mut State, entity: &Entity) -> Outcome<Done> {
    let db = &mut state.db;
    let version_id = entity
        .one("appStoreVersion")
        .unwrap_or_default()
        .to_string();
    let version = must(db, "appStoreVersions", &version_id, "appStoreVersion")?;
    if released(&version.text("appVersionState")) {
        return Err(state_error(
            "A phased release can not be added to a version that is already released.",
        ));
    }
    if db
        .pointing(
            "appStoreVersionPhasedReleases",
            "appStoreVersion",
            &version_id,
        )
        .is_some()
    {
        return Err(relationship_invalid(
            "appStoreVersion",
            "The App Store version already has a phased release.",
        ));
    }
    if entity
        .str("phasedReleaseState")
        .is_some_and(|wanted| wanted != "INACTIVE")
    {
        return Err(attribute_invalid(
            "phasedReleaseState",
            "A phased release starts when its version is released; create it as INACTIVE.",
        ));
    }
    let id = db.uuid();
    let mut made = res(
        id.clone(),
        json!({
            "phasedReleaseState": "INACTIVE",
            "startDate": null,
            "totalPauseDuration": 0,
            "currentDayNumber": 0,
        }),
    );
    made.one.insert("appStoreVersion".to_string(), version_id);
    db.insert("appStoreVersionPhasedReleases", made);
    Ok(Done::Made("appStoreVersionPhasedReleases", id))
}

/// Pauses, resumes or completes a running phased release. "You can pause
/// … at any time" and "release to all users" at any time; a release that
/// has not started or is complete takes neither.
pub fn update_phased(state: &mut State, now: i64, id: &str, entity: &Entity) -> Outcome<Done> {
    let phased = state
        .db
        .get_mut("appStoreVersionPhasedReleases", id)
        .expect("checked");
    let done = Done::Changed("appStoreVersionPhasedReleases", id.to_string());
    let Some(wanted) = entity.str("phasedReleaseState") else {
        return Ok(done);
    };
    let current = phased.text("phasedReleaseState");
    match (current.as_str(), wanted) {
        (from, to) if from == to => {}
        ("ACTIVE", "PAUSED") => phased.set("_pausedAt", now),
        ("PAUSED", "ACTIVE") => end_pause(phased, now),
        ("ACTIVE" | "PAUSED", "COMPLETE") => {
            if current == "PAUSED" {
                end_pause(phased, now);
            }
        }
        _ => {
            return Err(state_error(format!(
                "A phased release in state {current} can not be set to {wanted}."
            ))
            .pointer("/data/attributes/phasedReleaseState"));
        }
    }
    phased.set("phasedReleaseState", wanted);
    Ok(done)
}

fn end_pause(phased: &mut Res, now: i64) {
    let paused = now - phased.int("_pausedAt");
    phased.set("_pausedTotal", phased.int("_pausedTotal") + paused.max(0));
    phased.attrs.remove("_pausedAt");
}

/// Turns phased release off before it starts.
///
/// Not documented: whether Apple deletes a running one. Here it does not.
pub fn delete_phased(state: &mut State, id: &str) -> Outcome<Done> {
    let phased = state
        .db
        .get("appStoreVersionPhasedReleases", id)
        .expect("checked");
    if !phased.is("phasedReleaseState", "INACTIVE") {
        return Err(state_error(format!(
            "A phased release in state {} can not be deleted.",
            phased.text("phasedReleaseState")
        )));
    }
    state.db.remove("appStoreVersionPhasedReleases", id);
    Ok(Done::Gone)
}

/// Releases a version that App Review approved and that waits for the
/// developer. "If it's approved and the status changes to Pending Developer
/// Release, then you can release a version"
/// (<https://developer.apple.com/documentation/appstoreconnectapi/post-v1-appstoreversionreleaserequests>).
///
/// Not documented: what Apple answers in any other status, such as a
/// version that waits for its scheduled date. Here that is a 409.
pub fn release_request(state: &mut State, now: i64, entity: &Entity) -> Outcome<Done> {
    let db = &mut state.db;
    let version_id = entity
        .one("appStoreVersion")
        .unwrap_or_default()
        .to_string();
    let version = must(db, "appStoreVersions", &version_id, "appStoreVersion")?;
    let current = version.text("appVersionState");
    if current != "PENDING_DEVELOPER_RELEASE" {
        return Err(state_error(format!(
            "An App Store version in state {current} can not be released; it must be PENDING_DEVELOPER_RELEASE."
        ))
        .pointer("/data/relationships/appStoreVersion"));
    }
    release(db, &version_id, now);
    let id = db.uuid();
    db.insert("appStoreVersionReleaseRequests", res(id.clone(), json!({})));
    Ok(Done::Made("appStoreVersionReleaseRequests", id))
}

/// Puts a version on the store: the one there before is replaced, and a
/// phased release starts its first day.
pub fn release(db: &mut Db, version_id: &str, now: i64) {
    let Some(version) = db.get("appStoreVersions", version_id).cloned() else {
        return;
    };
    let before = db.ids("appStoreVersions", |other| {
        other.id != version_id
            && same_line(
                other,
                version.one("app").unwrap_or_default(),
                &version.text("platform"),
            )
            && other.is("appVersionState", "READY_FOR_DISTRIBUTION")
    });
    for old in before {
        set_version_state(db, &old, "REPLACED_WITH_NEW_VERSION");
        let phased = db.ids("appStoreVersionPhasedReleases", |phased| {
            phased.one("appStoreVersion") == Some(old.as_str())
        });
        for phased in phased {
            if let Some(phased) = db.get_mut("appStoreVersionPhasedReleases", &phased) {
                phased.set("phasedReleaseState", "COMPLETE");
            }
        }
    }
    set_version_state(db, version_id, "READY_FOR_DISTRIBUTION");
    for phased in db.each_mut("appStoreVersionPhasedReleases") {
        if phased.one("appStoreVersion") == Some(version_id)
            && phased.is("phasedReleaseState", "INACTIVE")
        {
            phased.set("phasedReleaseState", "ACTIVE");
            phased.set("startDate", date(now));
            phased.set("currentDayNumber", 1);
            phased.set("_started", now);
            phased.set("_pausedTotal", 0);
        }
    }
}

fn open_items(db: &Db, submission_id: &str) -> Vec<Res> {
    db.all("reviewSubmissionItems")
        .iter()
        .filter(|item| {
            item.one("reviewSubmission") == Some(submission_id) && !item.is("state", "REMOVED")
        })
        .cloned()
        .collect()
}

fn in_open_submission(db: &Db, version_id: &str) -> bool {
    db.all("reviewSubmissionItems").iter().any(|item| {
        item.one("appStoreVersion") == Some(version_id)
            && !item.is("state", "REMOVED")
            && item
                .one("reviewSubmission")
                .and_then(|id| db.get("reviewSubmissions", id))
                .is_some_and(|submission| !submission.is("state", "COMPLETE"))
    })
}

/// Starts a draft submission.
///
/// Not documented: that a second draft for the same platform is refused,
/// and the text. Apple is seen to answer that another review submission is
/// "still in progress".
pub fn create_submission(state: &mut State, entity: &Entity) -> Outcome<Done> {
    let db = &mut state.db;
    let app = entity.one("app").unwrap_or_default().to_string();
    must(db, "apps", &app, "app")?;
    let platform = entity.str("platform").unwrap_or("IOS").to_string();
    let draft = db.find("reviewSubmissions", |other| {
        other.one("app") == Some(app.as_str())
            && other.is("platform", &platform)
            && other.is("state", "READY_FOR_REVIEW")
    });
    if let Some(draft) = draft {
        return Err(relationship_invalid(
            "app",
            format!(
                "There is another reviewSubmission with id {} still in progress. You cannot create a new one until the previous one is complete.",
                draft.id
            ),
        ));
    }
    let id = db.uuid();
    let mut made = res(
        id.clone(),
        json!({ "platform": platform, "state": "READY_FOR_REVIEW", "submittedDate": null }),
    );
    made.one.insert("app".to_string(), app);
    db.insert("reviewSubmissions", made);
    Ok(Done::Made("reviewSubmissions", id))
}

/// Submits a draft (`submitted: true`) or takes a submission back
/// (`canceled: true`).
pub fn update_submission(state: &mut State, now: i64, id: &str, entity: &Entity) -> Outcome<Done> {
    let done = Done::Changed("reviewSubmissions", id.to_string());
    let submission = state
        .db
        .get("reviewSubmissions", id)
        .cloned()
        .expect("checked");
    let current = submission.text("state");
    if entity.bool("canceled") == Some(true) {
        let cancelable = matches!(
            current.as_str(),
            "WAITING_FOR_REVIEW" | "IN_REVIEW" | "UNRESOLVED_ISSUES"
        ) || (current == "READY_FOR_REVIEW" && state.knobs.drafts_can_be_canceled);
        if !cancelable {
            return Err(state_error(format!(
                "A review submission in state {current} can not be canceled."
            ))
            .pointer("/data/attributes/canceled"));
        }
        // A version taken back from review is "Developer Rejected"; one
        // that never went there is as it was.
        let back = if current == "READY_FOR_REVIEW" {
            "PREPARE_FOR_SUBMISSION"
        } else {
            "DEVELOPER_REJECTED"
        };
        close_submission(&mut state.db, id, back);
        return Ok(done);
    }
    if entity.bool("submitted") == Some(true) {
        if !matches!(current.as_str(), "READY_FOR_REVIEW" | "UNRESOLVED_ISSUES") {
            return Err(state_error(format!(
                "A review submission in state {current} can not be submitted."
            ))
            .pointer("/data/attributes/submitted"));
        }
        let items = open_items(&state.db, id);
        if items.is_empty() {
            return Err(state_error(
                "A review submission needs at least one item before it can be submitted.",
            )
            .pointer("/data/attributes/submitted"));
        }
        for item in &items {
            if let Some(version) = item.one("appStoreVersion") {
                not_ready(state, version)?;
            }
        }
        let db = &mut state.db;
        for item in &items {
            if let Some(item) = db.get_mut("reviewSubmissionItems", &item.id) {
                item.set("state", "READY_FOR_REVIEW");
            }
            if let Some(version) = item.one("appStoreVersion") {
                set_version_state(db, version, "WAITING_FOR_REVIEW");
            }
        }
        let submission = db.get_mut("reviewSubmissions", id).expect("checked");
        submission.set("state", "WAITING_FOR_REVIEW");
        submission.set("submittedDate", date(now));
        return Ok(done);
    }
    if let Some(platform) = entity.str("platform") {
        if current != "READY_FOR_REVIEW" || !open_items(&state.db, id).is_empty() {
            return Err(attribute_locked("platform"));
        }
        let submission = state.db.get_mut("reviewSubmissions", id).expect("checked");
        submission.set("platform", platform);
    }
    Ok(done)
}

/// Ends a submission the developer took back.
fn close_submission(db: &mut Db, id: &str, version_state: &str) {
    for item in open_items(db, id) {
        if let Some(item) = db.get_mut("reviewSubmissionItems", &item.id) {
            item.set("state", "REMOVED");
        }
        if let Some(version) = item.one("appStoreVersion") {
            set_version_state(db, version, version_state);
        }
    }
    if let Some(submission) = db.get_mut("reviewSubmissions", id) {
        submission.set("state", "COMPLETE");
    }
}

/// Adds a version to a draft submission. Apple checks here that the version
/// can be reviewed and lists everything missing.
pub fn create_item(state: &mut State, entity: &Entity) -> Outcome<Done> {
    let submission_id = entity
        .one("reviewSubmission")
        .unwrap_or_default()
        .to_string();
    let submission = must(
        &state.db,
        "reviewSubmissions",
        &submission_id,
        "reviewSubmission",
    )?
    .clone();
    if !submission.is("state", "READY_FOR_REVIEW") {
        return Err(state_error(format!(
            "Items can not be added to a review submission in state {}.",
            submission.text("state")
        ))
        .pointer("/data/relationships/reviewSubmission"));
    }
    // Events, product pages and the like are not kept here, so a request
    // that names one names nothing.
    if let Some((name, id)) = entity
        .one
        .iter()
        .find(|(name, _)| !matches!(name.as_str(), "reviewSubmission" | "appStoreVersion"))
    {
        return Err(relationship_invalid(
            name,
            format!("There is no resource for the relationship '{name}' with id '{id}'"),
        ));
    }
    let Some(version_id) = entity.one("appStoreVersion").map(str::to_string) else {
        return Err(super::errors::unprocessable(
            "A review submission item needs exactly one thing to review",
        ));
    };
    let version = must(
        &state.db,
        "appStoreVersions",
        &version_id,
        "appStoreVersion",
    )?
    .clone();
    let wrong_line = version.one("app") != submission.one("app")
        || version.text("platform") != submission.text("platform");
    if wrong_line {
        return Err(relationship_invalid(
            "appStoreVersion",
            "The App Store version does not belong to the review submission's app and platform.",
        ));
    }
    let current = version.text("appVersionState");
    if !editable(&current) || in_open_submission(&state.db, &version_id) {
        return Err(Problem::new(
            409,
            "STATE_ERROR.ENTITY_STATE_INVALID",
            &format!("appStoreVersions with id '{version_id}' is not in valid state."),
            format!(
                "An App Store version in state {current} can not be added to a review submission."
            ),
        )
        .pointer("/data/relationships/appStoreVersion"));
    }
    not_ready(state, &version_id)?;
    let db = &mut state.db;
    let id = db.uuid();
    let mut made = res(id.clone(), json!({ "state": "READY_FOR_REVIEW" }));
    made.one
        .insert("reviewSubmission".to_string(), submission_id.clone());
    made.one
        .insert("appStoreVersion".to_string(), version_id.clone());
    db.insert("reviewSubmissionItems", made);
    set_version_state(db, &version_id, "READY_FOR_REVIEW");
    if let Some(submission) = db.get_mut("reviewSubmissions", &submission_id) {
        submission
            .one
            .insert("appStoreVersionForReview".to_string(), version_id);
    }
    Ok(Done::Made("reviewSubmissionItems", id))
}

/// Takes an item out of a draft.
pub fn delete_item(state: &mut State, id: &str) -> Outcome<Done> {
    let db = &mut state.db;
    let item = db
        .get("reviewSubmissionItems", id)
        .cloned()
        .expect("checked");
    let submission_id = item.one("reviewSubmission").unwrap_or_default().to_string();
    let draft = db
        .get("reviewSubmissions", &submission_id)
        .is_some_and(|submission| submission.is("state", "READY_FOR_REVIEW"));
    if !draft {
        return Err(state_error(
            "An item can only be deleted from a review submission that was not submitted.",
        ));
    }
    db.remove("reviewSubmissionItems", id);
    if let Some(version) = item.one("appStoreVersion") {
        set_version_state(db, version, "PREPARE_FOR_SUBMISSION");
    }
    if let Some(submission) = db.get_mut("reviewSubmissions", &submission_id) {
        submission.one.remove("appStoreVersionForReview");
    }
    Ok(Done::Gone)
}

/// `removed: true` takes a rejected item out of a submission with
/// unresolved issues; `resolved: true` marks its issue as answered.
pub fn update_item(state: &mut State, id: &str, entity: &Entity) -> Outcome<Done> {
    let db = &mut state.db;
    let item = db
        .get("reviewSubmissionItems", id)
        .cloned()
        .expect("checked");
    let submission_id = item.one("reviewSubmission").unwrap_or_default().to_string();
    let unresolved = db
        .get("reviewSubmissions", &submission_id)
        .is_some_and(|submission| submission.is("state", "UNRESOLVED_ISSUES"));
    if !unresolved {
        return Err(state_error(
            "An item can only be changed in a review submission with unresolved issues.",
        ));
    }
    if entity.bool("removed") == Some(true) {
        if let Some(item) = db.get_mut("reviewSubmissionItems", id) {
            item.set("state", "REMOVED");
        }
        if let Some(version) = item.one("appStoreVersion") {
            set_version_state(db, version, "DEVELOPER_REJECTED");
        }
        if open_items(db, &submission_id).is_empty()
            && let Some(submission) = db.get_mut("reviewSubmissions", &submission_id)
        {
            submission.set("state", "COMPLETE");
        }
    } else if entity.bool("resolved") == Some(true)
        && let Some(item) = db.get_mut("reviewSubmissionItems", id)
    {
        item.set("state", "READY_FOR_REVIEW");
    }
    Ok(Done::Changed("reviewSubmissionItems", id.to_string()))
}

fn required(code: &str, what: &str, name: &str) -> Value {
    Problem::new(
        409,
        code,
        &format!("The provided entity is missing a required {what}"),
        format!("You must provide a value for the {what} '{name}' with this request"),
    )
    .pointer(format!("/data/{what}s/{name}"))
    .to_json()
}

fn missing_attribute(name: &str) -> Value {
    required("ENTITY_ERROR.ATTRIBUTE.REQUIRED", "attribute", name)
}

fn missing_relationship(name: &str) -> Value {
    required("ENTITY_ERROR.RELATIONSHIP.REQUIRED", "relationship", name)
}

/// Age rating answers a submission can do without: overrides, and answers
/// only some apps give.
const OPTIONAL_AGE_RATING: [&str; 6] = [
    "ageRatingOverride",
    "ageRatingOverrideV2",
    "koreaAgeRatingOverride",
    "kidsAgeBand",
    "developerAgeRatingInfoUrl",
    "gracRatingClassificationNumber",
];

/// What stops App Review from taking a version, by the resource each
/// reason is about: no processed build, no export compliance answer, a
/// listing with required text missing, no review contact, an unanswered age
/// rating question, and whatever a test planted.
///
/// Apple's "required" fields are in App Store Connect Help ("Required,
/// localizable and editable properties"). Not documented: the exact list of
/// checks behind the API, and the texts.
pub fn readiness(state: &State, version_id: &str) -> BTreeMap<String, Vec<Value>> {
    let db = &state.db;
    let mut found: BTreeMap<String, Vec<Value>> = BTreeMap::new();
    let Some(version) = db.get("appStoreVersions", version_id) else {
        return found;
    };
    let app = version.one("app").unwrap_or_default();
    let version_path = format!("/v1/appStoreVersions/{version_id}");
    let mut add = |path: String, error: Value| found.entry(path).or_default().push(error);
    match version.one("build").and_then(|id| db.get("builds", id)) {
        None => add(version_path.clone(), missing_relationship("build")),
        Some(build) => {
            let path = format!("/v1/builds/{}", build.id);
            if !build.is("processingState", "VALID") || build.bool("expired") == Some(true) {
                add(
                    path.clone(),
                    state_error(
                        "The build is expired or was not processed, so it can not be reviewed.",
                    )
                    .to_json(),
                );
            }
            if build.bool("usesNonExemptEncryption").is_none() {
                add(path, missing_attribute("usesNonExemptEncryption"));
            }
        }
    }
    if version.blank("copyright") {
        add(version_path.clone(), missing_attribute("copyright"));
    }
    let first = !ever_released(db, app, &version.text("platform"));
    for localization in db.all("appStoreVersionLocalizations") {
        if localization.one("appStoreVersion") != Some(version_id) {
            continue;
        }
        let path = format!("/v1/appStoreVersionLocalizations/{}", localization.id);
        for name in ["description", "keywords", "supportUrl"] {
            if localization.blank(name) {
                add(path.clone(), missing_attribute(name));
            }
        }
        if !first && localization.blank("whatsNew") {
            add(path, missing_attribute("whatsNew"));
        }
        for unfinished in super::screenshots::unfinished(db, &localization.id) {
            add(
                format!("/v1/appScreenshots/{unfinished}"),
                state_error("The screenshot is still processing, or its processing failed.")
                    .to_json(),
            );
        }
    }
    match db.pointing("appStoreReviewDetails", "appStoreVersion", version_id) {
        None => add(version_path, missing_relationship("appStoreReviewDetail")),
        Some(detail) => {
            for name in [
                "contactFirstName",
                "contactLastName",
                "contactPhone",
                "contactEmail",
            ] {
                if detail.blank(name) {
                    add(
                        format!("/v1/appStoreReviewDetails/{}", detail.id),
                        missing_attribute(name),
                    );
                }
            }
        }
    }
    let declaration = db
        .pointing("appInfos", "app", app)
        .and_then(|info| db.pointing("ageRatingDeclarations", "appInfo", &info.id));
    if let Some(declaration) = declaration {
        let shape = &super::spec::spec().types["ageRatingDeclarations"];
        for name in shape.attributes.keys() {
            let unanswered = declaration.attrs.get(name).is_none_or(Value::is_null);
            if unanswered && !OPTIONAL_AGE_RATING.contains(&name.as_str()) {
                add(
                    format!("/v1/ageRatingDeclarations/{}", declaration.id),
                    missing_attribute(name),
                );
            }
        }
    }
    for block in state.blocks.get(app).into_iter().flatten() {
        add(
            block.path.clone(),
            Problem::new(
                409,
                &block.code,
                "The resource is not ready for review",
                &block.detail,
            )
            .to_json(),
        );
    }
    found
}

/// The 409 for a version that is not ready. The reasons are under
/// `meta.associatedErrors`, keyed by the path of the resource each is about.
fn not_ready(state: &State, version_id: &str) -> Outcome<()> {
    let reasons = readiness(state, version_id);
    if reasons.is_empty() {
        return Ok(());
    }
    Err(Problem::new(
        409,
        "STATE_ERROR.ENTITY_STATE_INVALID",
        &format!("appStoreVersions with id '{version_id}' is not in valid state."),
        "This resource cannot be reviewed, please check associated errors to see why.",
    )
    .meta(json!({ "associatedErrors": reasons })))
}

/// App Review picks a waiting submission up.
pub fn start_review(db: &mut Db, submission_id: &str) -> Result<(), String> {
    let submission = db
        .get("reviewSubmissions", submission_id)
        .ok_or("no such review submission")?;
    if !submission.is("state", "WAITING_FOR_REVIEW") {
        return Err(format!(
            "the review submission is {}, not WAITING_FOR_REVIEW",
            submission.text("state")
        ));
    }
    for item in open_items(db, submission_id) {
        if let Some(version) = item.one("appStoreVersion") {
            set_version_state(db, version, "IN_REVIEW");
        }
    }
    db.get_mut("reviewSubmissions", submission_id)
        .expect("checked")
        .set("state", "IN_REVIEW");
    Ok(())
}

/// App Review decides. An approved version is released at once, waits for
/// the developer or waits for its date, by its `releaseType`.
pub fn review(db: &mut Db, submission_id: &str, verdict: &Review, now: i64) -> Result<(), String> {
    let submission = db
        .get("reviewSubmissions", submission_id)
        .ok_or("no such review submission")?;
    if !matches!(
        submission.text("state").as_str(),
        "WAITING_FOR_REVIEW" | "IN_REVIEW"
    ) {
        return Err(format!(
            "the review submission is {}, not with App Review",
            submission.text("state")
        ));
    }
    let (item_state, submission_state) = match verdict {
        Review::Approve => ("APPROVED", "COMPLETE"),
        Review::Reject { .. } | Review::RejectMetadata { .. } => ("REJECTED", "UNRESOLVED_ISSUES"),
    };
    for item in open_items(db, submission_id) {
        if let Some(item) = db.get_mut("reviewSubmissionItems", &item.id) {
            item.set("state", item_state);
        }
        let Some(version_id) = item.one("appStoreVersion") else {
            continue;
        };
        match verdict {
            Review::Reject { .. } => set_version_state(db, version_id, "REJECTED"),
            Review::RejectMetadata { .. } => set_version_state(db, version_id, "METADATA_REJECTED"),
            Review::Approve => {
                let version = db
                    .get("appStoreVersions", version_id)
                    .expect("an item's version");
                let due = version
                    .str("earliestReleaseDate")
                    .and_then(seconds)
                    .is_none_or(|at| at <= now);
                match version.text("releaseType").as_str() {
                    "MANUAL" => set_version_state(db, version_id, "PENDING_DEVELOPER_RELEASE"),
                    "SCHEDULED" if !due => {
                        set_version_state(db, version_id, "PENDING_APPLE_RELEASE")
                    }
                    _ => release(db, version_id, now),
                }
            }
        }
    }
    let submission = db
        .get_mut("reviewSubmissions", submission_id)
        .expect("checked");
    submission.set("state", submission_state);
    if let Review::Reject { reasons } | Review::RejectMetadata { reasons } = verdict {
        submission.set("_reasons", json!(reasons));
    }
    Ok(())
}

/// What time alone changes: a scheduled version is released when its date
/// comes, and a running phased release moves on a day at a time.
pub fn tick(db: &mut Db, now: i64) {
    let due = db.ids("appStoreVersions", |version| {
        version.is("appVersionState", "PENDING_APPLE_RELEASE")
            && version
                .str("earliestReleaseDate")
                .and_then(seconds)
                .is_none_or(|at| at <= now)
    });
    for version in due {
        release(db, &version, now);
    }
    for phased in db.each_mut("appStoreVersionPhasedReleases") {
        let current = phased.text("phasedReleaseState");
        if current == "PAUSED" {
            // Not documented: what happens once the 30 days are used up.
            // Here the release resumes.
            let paused = phased.int("_pausedTotal") + now - phased.int("_pausedAt");
            if paused >= LONGEST_PAUSE_SECS {
                end_pause(phased, now);
                phased.set("phasedReleaseState", "ACTIVE");
            }
        }
        let pausing = phased
            .attrs
            .get("_pausedAt")
            .and_then(Value::as_i64)
            .map_or(0, |at| now - at);
        let paused = phased.int("_pausedTotal") + pausing;
        // Not documented: the unit of `totalPauseDuration`. Days here.
        phased.set("totalPauseDuration", paused / DAY_SECS);
        if !matches!(current.as_str(), "ACTIVE" | "PAUSED") {
            continue;
        }
        let day = 1 + (now - phased.int("_started") - paused).max(0) / DAY_SECS;
        if day > PHASED_DAYS {
            phased.set("currentDayNumber", PHASED_DAYS);
            phased.set("phasedReleaseState", "COMPLETE");
        } else {
            phased.set("currentDayNumber", day);
        }
    }
}

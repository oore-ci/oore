//! Builds and TestFlight: <https://developer.apple.com/documentation/appstoreconnectapi/builds>,
//! <https://developer.apple.com/documentation/appstoreconnectapi/prerelease-versions-and-beta-testers>.
//!
//! A build arrives through an upload (see `altool`), is `PROCESSING`, and
//! ends `VALID`, `INVALID` or `FAILED`. Until its export compliance is
//! answered it is "Missing Compliance" and no tester gets it
//! (<https://developer.apple.com/help/app-store-connect/manage-app-information/overview-of-export-compliance>).
//! A build expires 90 days after upload
//! (<https://developer.apple.com/help/app-store-connect/test-a-beta-version/testflight-overview>).
//! Builds for external testers need Beta App Review first.

use serde_json::{Value, json};

use super::errors::{
    Outcome, Problem, attribute_duplicate, attribute_invalid, relationship_invalid,
    state as state_error,
};
use super::state::State;
use super::store::{Db, Res, date, res};
use super::write::{Done, Entity, must};

const BUILD_LIFE_SECS: i64 = 90 * 24 * 3600;

/// How Apple's processing of an uploaded build ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Processed {
    Valid,
    Invalid,
    Failed,
}

/// What Beta App Review decided about a build.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BetaReview {
    Approve,
    Reject,
}

/// The version train of an app, made on its first upload.
fn train(db: &mut Db, app: &str, version: &str) -> String {
    let known = db.find("preReleaseVersions", |train| {
        train.one("app") == Some(app) && train.is("version", version) && train.is("platform", "IOS")
    });
    if let Some(known) = known {
        return known.id.clone();
    }
    let id = db.uuid();
    let mut made = res(id, json!({ "version": version, "platform": "IOS" }));
    made.one.insert("app".to_string(), app.to_string());
    db.insert("preReleaseVersions", made)
}

/// A build as it is right after its upload: listed, and still processing.
pub fn receive_build(
    db: &mut Db,
    app: &str,
    version: &str,
    build_number: &str,
    now: i64,
) -> String {
    let train = train(db, app, version);
    let id = db.uuid();
    let mut build = res(
        id.clone(),
        json!({
            "version": build_number,
            "uploadedDate": date(now),
            "expirationDate": date(now + BUILD_LIFE_SECS),
            "expired": false,
            "minOsVersion": "15.0",
            "processingState": "PROCESSING",
            "buildAudienceType": "APP_STORE_ELIGIBLE",
            "usesNonExemptEncryption": null,
            "_expires": now + BUILD_LIFE_SECS,
        }),
    );
    build.one.insert("app".to_string(), app.to_string());
    build.one.insert("preReleaseVersion".to_string(), train);
    db.insert("builds", build);
    let detail_id = db.uuid();
    let mut detail = res(detail_id, json!({ "autoNotifyEnabled": false }));
    detail.one.insert("build".to_string(), id.clone());
    db.insert("buildBetaDetails", detail);
    refresh(db);
    id
}

pub fn finish_processing(db: &mut Db, build_id: &str, outcome: Processed) -> Result<(), String> {
    let build = db.get_mut("builds", build_id).ok_or("no such build")?;
    if !build.is("processingState", "PROCESSING") {
        return Err(format!(
            "the build is already {}",
            build.text("processingState")
        ));
    }
    build.set(
        "processingState",
        match outcome {
            Processed::Valid => "VALID",
            Processed::Invalid => "INVALID",
            Processed::Failed => "FAILED",
        },
    );
    refresh(db);
    Ok(())
}

pub fn expire(db: &mut Db, build_id: &str) -> Result<(), String> {
    let build = db.get_mut("builds", build_id).ok_or("no such build")?;
    build.set("expired", true);
    refresh(db);
    Ok(())
}

pub fn beta_review(db: &mut Db, build_id: &str, verdict: BetaReview) -> Result<(), String> {
    let submission = db
        .ids("betaAppReviewSubmissions", |submission| {
            submission.one("build") == Some(build_id)
        })
        .pop()
        .ok_or("the build was not submitted for beta review")?;
    let submission = db
        .get_mut("betaAppReviewSubmissions", &submission)
        .expect("just found");
    submission.set(
        "betaReviewState",
        match verdict {
            BetaReview::Approve => "APPROVED",
            BetaReview::Reject => "REJECTED",
        },
    );
    refresh(db);
    Ok(())
}

/// Builds expire by the clock.
pub fn tick(db: &mut Db, now: i64) {
    for build in db.each_mut("builds") {
        if build.int("_expires") <= now {
            build.set("expired", true);
        }
    }
    refresh(db);
}

/// Works out each build's `internalBuildState` and `externalBuildState`
/// from the build, its groups and its beta review.
fn refresh(db: &mut Db) {
    let mut states = Vec::new();
    for build in db.all("builds") {
        let processing = build.text("processingState");
        let stopped = if build.bool("expired") == Some(true) {
            Some("EXPIRED")
        } else if processing == "PROCESSING" {
            Some("PROCESSING")
        } else if processing != "VALID" {
            Some("PROCESSING_EXCEPTION")
        } else if build.bool("usesNonExemptEncryption").is_none() {
            Some("MISSING_EXPORT_COMPLIANCE")
        } else {
            None
        };
        let app = build.one("app");
        let in_group = |internal: bool| {
            db.all("betaGroups").iter().any(|group| {
                group.bool("isInternalGroup") == Some(internal)
                    && (build.many("betaGroups").contains(&group.id)
                        || (internal
                            && group.one("app") == app
                            && group.bool("hasAccessToAllBuilds") == Some(true)))
            })
        };
        let review = db
            .all("betaAppReviewSubmissions")
            .iter()
            .rfind(|submission| submission.one("build") == Some(build.id.as_str()))
            .map(|submission| submission.text("betaReviewState"));
        let internal = stopped.unwrap_or(if in_group(true) {
            "IN_BETA_TESTING"
        } else {
            "READY_FOR_BETA_TESTING"
        });
        let external = stopped.unwrap_or(match review.as_deref() {
            Some("WAITING_FOR_REVIEW") => "WAITING_FOR_BETA_REVIEW",
            Some("IN_REVIEW") => "IN_BETA_REVIEW",
            Some("REJECTED") => "BETA_REJECTED",
            Some("APPROVED") if in_group(false) => "IN_BETA_TESTING",
            Some("APPROVED") => "BETA_APPROVED",
            _ => "READY_FOR_BETA_SUBMISSION",
        });
        states.push((build.id.clone(), internal, external));
    }
    for (build, internal, external) in states {
        for detail in db.each_mut("buildBetaDetails") {
            if detail.one("build") == Some(build.as_str()) {
                detail.set("internalBuildState", internal);
                detail.set("externalBuildState", external);
            }
        }
    }
}

/// Answers export compliance, or expires the build by hand.
///
/// Not documented: that the answer can be given once. Apple is seen to
/// refuse a second one with "You cannot update when the value is already
/// set."
pub fn update_build(state: &mut State, id: &str, entity: &Entity) -> Outcome<Done> {
    let db = &mut state.db;
    let build = db.get_mut("builds", id).expect("checked");
    if let Some(answer) = entity.bool("usesNonExemptEncryption") {
        if build.bool("usesNonExemptEncryption").is_some() {
            return Err(attribute_invalid(
                "usesNonExemptEncryption",
                "You cannot update when the value is already set.",
            ));
        }
        build.set("usesNonExemptEncryption", answer);
    }
    match entity.bool("expired") {
        Some(true) => build.set("expired", true),
        Some(false) if build.bool("expired") == Some(true) => {
            return Err(attribute_invalid(
                "expired",
                "An expired build can not be made available again.",
            ));
        }
        _ => {}
    }
    refresh(db);
    Ok(Done::Changed("builds", id.to_string()))
}

/// A build testers can be given: processed, not expired.
fn testable(build: &Res) -> Outcome<()> {
    if build.is("processingState", "VALID") && build.bool("expired") != Some(true) {
        return Ok(());
    }
    Err(state_error(
        "The build is expired or was not processed, so it can not be given to testers.",
    ))
}

/// Gives a build to groups.
///
/// Not documented: the refusals. Apple is seen to answer "Cannot add
/// internal group to a build." for an internal group that already gets
/// every build.
pub fn link_build_groups(
    db: &mut Db,
    build_id: &str,
    groups: &[String],
    add: bool,
) -> Outcome<Done> {
    let build = db.get("builds", build_id).cloned().expect("checked");
    if add {
        testable(&build)?;
    }
    for group_id in groups {
        let Some(group) = db.get("betaGroups", group_id) else {
            return Err(relationship_invalid(
                "betaGroups",
                format!("There is no resource of type 'betaGroups' with id '{group_id}'"),
            )
            .pointer("/data"));
        };
        if !add {
            continue;
        }
        if group.one("app") != build.one("app") {
            return Err(relationship_invalid(
                "betaGroups",
                "The beta group belongs to another app.",
            )
            .pointer("/data"));
        }
        let internal = group.bool("isInternalGroup") == Some(true);
        if internal && group.bool("hasAccessToAllBuilds") == Some(true) {
            return Err(relationship_invalid(
                "betaGroups",
                "Cannot add internal group to a build.",
            )
            .pointer("/data"));
        }
        if !internal && build.bool("usesNonExemptEncryption").is_none() {
            return Err(state_error(
                "The build is missing export compliance, so it can not be given to external testers.",
            ));
        }
    }
    let build = db.get_mut("builds", build_id).expect("checked");
    let held = build.many.entry("betaGroups".to_string()).or_default();
    for group in groups {
        held.retain(|known| known != group);
        if add {
            held.push(group.clone());
        }
    }
    refresh(db);
    Ok(Done::Gone)
}

pub fn link_group_builds(
    db: &mut Db,
    group_id: &str,
    builds: &[String],
    add: bool,
) -> Outcome<Done> {
    for build in builds {
        if db.get("builds", build).is_none() {
            return Err(relationship_invalid(
                "builds",
                format!("There is no resource of type 'builds' with id '{build}'"),
            )
            .pointer("/data"));
        }
        link_build_groups(db, build, &[group_id.to_string()], add)?;
    }
    Ok(Done::Gone)
}

pub fn link_group_testers(
    db: &mut Db,
    group_id: &str,
    testers: &[String],
    add: bool,
) -> Outcome<Done> {
    for tester in testers {
        if db.get("betaTesters", tester).is_none() {
            return Err(relationship_invalid(
                "betaTesters",
                format!("There is no resource of type 'betaTesters' with id '{tester}'"),
            )
            .pointer("/data"));
        }
    }
    let group = db.get_mut("betaGroups", group_id).expect("checked");
    let held = group.many.entry("betaTesters".to_string()).or_default();
    for tester in testers {
        held.retain(|known| known != tester);
        if add {
            held.push(tester.clone());
        }
    }
    Ok(Done::Gone)
}

pub fn add_group(
    db: &mut Db,
    app: &str,
    attrs: &serde_json::Map<String, Value>,
    now: i64,
) -> String {
    let id = db.uuid();
    let mut group = res(
        id,
        json!({
            "isInternalGroup": false,
            "hasAccessToAllBuilds": false,
            "publicLinkEnabled": false,
            "publicLinkLimitEnabled": false,
            "feedbackEnabled": true,
            "createdDate": date(now),
        }),
    );
    for (name, value) in attrs {
        group.set(name, value.clone());
    }
    group.one.insert("app".to_string(), app.to_string());
    db.insert("betaGroups", group)
}

pub fn create_group(state: &mut State, now: i64, entity: &Entity) -> Outcome<Done> {
    let db = &mut state.db;
    let app = entity.one("app").unwrap_or_default().to_string();
    must(db, "apps", &app, "app")?;
    let name = entity.str("name").unwrap_or_default();
    let taken = db.find("betaGroups", |group| {
        group.one("app") == Some(app.as_str()) && group.is("name", name)
    });
    if taken.is_some() {
        return Err(attribute_duplicate(
            "name",
            format!("The app already has a beta group named '{name}'."),
        ));
    }
    let id = add_group(db, &app, &entity.attrs, now);
    if let Some(testers) = entity.many.get("betaTesters") {
        link_group_testers(db, &id, testers, true)?;
    }
    if let Some(builds) = entity.many.get("builds") {
        link_group_builds(db, &id, builds, true)?;
    }
    Ok(Done::Made("betaGroups", id))
}

pub fn update_group(state: &mut State, id: &str, entity: &Entity) -> Outcome<Done> {
    let group = state.db.get_mut("betaGroups", id).expect("checked");
    for (name, value) in &entity.attrs {
        group.set(name, value.clone());
    }
    Ok(Done::Changed("betaGroups", id.to_string()))
}

pub fn delete_group(state: &mut State, id: &str) -> Outcome<Done> {
    let db = &mut state.db;
    db.remove("betaGroups", id);
    for build in db.each_mut("builds") {
        if let Some(groups) = build.many.get_mut("betaGroups") {
            groups.retain(|group| group != id);
        }
    }
    refresh(db);
    Ok(Done::Gone)
}

pub fn add_tester(db: &mut Db, email: &str, first: &str, last: &str) -> String {
    let id = db.uuid();
    db.insert(
        "betaTesters",
        res(
            id,
            json!({
                "email": email,
                "firstName": first,
                "lastName": last,
                "inviteType": "EMAIL",
                "state": "INVITED",
            }),
        ),
    )
}

/// Invites a tester into groups. A person Apple already knows by email is
/// the same tester.
///
/// Not documented: what Apple answers for a tester who is already in every
/// group named. Here that is a 409.
pub fn create_tester(state: &mut State, entity: &Entity) -> Outcome<Done> {
    let db = &mut state.db;
    let email = entity.str("email").unwrap_or_default().to_string();
    if !email.contains('@') {
        return Err(attribute_invalid(
            "email",
            format!("'{email}' is not a valid email address"),
        ));
    }
    let groups = entity.many.get("betaGroups").cloned().unwrap_or_default();
    let builds = entity.many.get("builds").cloned().unwrap_or_default();
    for group in &groups {
        must(db, "betaGroups", group, "betaGroups")?;
    }
    for build in &builds {
        must(db, "builds", build, "builds")?;
    }
    let known = db
        .find("betaTesters", |tester| tester.is("email", &email))
        .map(|tester| tester.id.clone());
    let everywhere = known.as_ref().is_some_and(|tester| {
        groups.iter().all(|group| {
            db.get("betaGroups", group)
                .is_some_and(|group| group.many("betaTesters").contains(tester))
        })
    });
    if everywhere {
        return Err(attribute_duplicate(
            "email",
            "Tester(s) cannot be assigned: the tester is already in the beta group.",
        ));
    }
    let id = known.unwrap_or_else(|| {
        add_tester(
            db,
            &email,
            entity.str("firstName").unwrap_or_default(),
            entity.str("lastName").unwrap_or_default(),
        )
    });
    for group in &groups {
        link_group_testers(db, group, std::slice::from_ref(&id), true)?;
    }
    for build in &builds {
        let build = db.get_mut("builds", build).expect("checked");
        build
            .many
            .entry("individualTesters".to_string())
            .or_default()
            .push(id.clone());
    }
    Ok(Done::Made("betaTesters", id))
}

pub fn delete_tester(state: &mut State, id: &str) -> Outcome<Done> {
    let db = &mut state.db;
    db.remove("betaTesters", id);
    for kind in ["betaGroups", "builds"] {
        for holder in db.each_mut(kind) {
            for testers in holder.many.values_mut() {
                testers.retain(|tester| tester != id);
            }
        }
    }
    Ok(Done::Gone)
}

/// "What to Test" in one language.
pub fn create_build_localization(state: &mut State, entity: &Entity) -> Outcome<Done> {
    let db = &mut state.db;
    let build = entity.one("build").unwrap_or_default().to_string();
    must(db, "builds", &build, "build")?;
    let locale = entity.str("locale").unwrap_or_default();
    let taken = db.find("betaBuildLocalizations", |other| {
        other.one("build") == Some(build.as_str()) && other.is("locale", locale)
    });
    if taken.is_some() {
        return Err(attribute_duplicate(
            "locale",
            format!("The build already has a localization for '{locale}'."),
        ));
    }
    check_whats_new(entity)?;
    let id = db.uuid();
    let mut made = res(id.clone(), Value::Object(entity.attrs.clone()));
    made.one.insert("build".to_string(), build);
    db.insert("betaBuildLocalizations", made);
    Ok(Done::Made("betaBuildLocalizations", id))
}

/// "What to Test" holds up to 4,000 characters.
fn check_whats_new(entity: &Entity) -> Outcome<()> {
    if entity
        .str("whatsNew")
        .is_some_and(|text| text.chars().count() > 4000)
    {
        return Err(attribute_invalid(
            "whatsNew",
            "The attribute 'whatsNew' can be at most 4000 characters long.",
        ));
    }
    Ok(())
}

pub fn update_build_localization(state: &mut State, id: &str, entity: &Entity) -> Outcome<Done> {
    check_whats_new(entity)?;
    let localization = state
        .db
        .get_mut("betaBuildLocalizations", id)
        .expect("checked");
    for (name, value) in &entity.attrs {
        localization.set(name, value.clone());
    }
    Ok(Done::Changed("betaBuildLocalizations", id.to_string()))
}

/// Sends a build to Beta App Review.
///
/// Not documented: the refusals and their codes. Apple is seen to name
/// `ANOTHER_BUILD_IN_REVIEW` when the app already has a build waiting.
pub fn create_beta_submission(state: &mut State, now: i64, entity: &Entity) -> Outcome<Done> {
    let db = &mut state.db;
    let build_id = entity.one("build").unwrap_or_default().to_string();
    let build = must(db, "builds", &build_id, "build")?.clone();
    testable(&build)?;
    if build.bool("usesNonExemptEncryption").is_none() {
        return Err(state_error(
            "The build is missing export compliance, so it can not be submitted for beta review.",
        ));
    }
    let pending = |submission: &Res| {
        matches!(
            submission.text("betaReviewState").as_str(),
            "WAITING_FOR_REVIEW" | "IN_REVIEW"
        )
    };
    let own = db.pointing("betaAppReviewSubmissions", "build", &build_id);
    if own.is_some_and(|own| pending(own) || own.is("betaReviewState", "APPROVED")) {
        return Err(relationship_invalid(
            "build",
            "The build was already submitted for beta review.",
        ));
    }
    let other = db.find("betaAppReviewSubmissions", |submission| {
        pending(submission)
            && submission
                .one("build")
                .and_then(|id| db.get("builds", id))
                .is_some_and(|other| other.one("app") == build.one("app"))
    });
    if other.is_some() {
        return Err(Problem::new(
            422,
            "ENTITY_UNPROCESSABLE.ANOTHER_BUILD_IN_REVIEW",
            "The request entity is not a valid request entity",
            "Another build is in review.",
        ));
    }
    if let Some(old) = own.map(|own| own.id.clone()) {
        db.remove("betaAppReviewSubmissions", &old);
    }
    let id = db.uuid();
    let mut made = res(
        id.clone(),
        json!({ "betaReviewState": "WAITING_FOR_REVIEW", "submittedDate": date(now) }),
    );
    made.one.insert("build".to_string(), build_id);
    db.insert("betaAppReviewSubmissions", made);
    refresh(db);
    Ok(Done::Made("betaAppReviewSubmissions", id))
}

pub fn update_beta_detail(state: &mut State, id: &str, entity: &Entity) -> Outcome<Done> {
    let detail = state.db.get_mut("buildBetaDetails", id).expect("checked");
    for (name, value) in &entity.attrs {
        detail.set(name, value.clone());
    }
    Ok(Done::Changed("buildBetaDetails", id.to_string()))
}

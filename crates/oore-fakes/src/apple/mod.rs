//! The App Store Connect stand-in: the App Store Connect API as Apple's
//! documents describe it (<https://developer.apple.com/documentation/appstoreconnectapi>),
//! with state, so a test can run a release from upload to phased release and
//! play Apple's side of it.
//!
//! Paths, parameters and shapes are checked against a table cut from
//! Apple's OpenAPI document (`spec`). What happens when (which statuses a
//! build, a version or a submission passes through, and what each refuses)
//! is in `release`, `testflight` and `provisioning`, each naming the pages
//! it follows and what those pages leave open.
//!
//! A test plays Apple with the methods on [`Apple`]: an upload arrives
//! ([`Apple::receive_build`]), processing ends ([`Apple::finish_processing`]),
//! App Review decides ([`Apple::review`]), days pass
//! ([`Apple::advance_phased_release`]), a key is revoked
//! ([`Apple::revoke_key`]).

mod altool;
mod auth;
mod errors;
mod provisioning;
mod release;
mod render;
mod screenshots;
mod spec;
mod state;
mod store;
mod testflight;
mod write;

use std::sync::{Arc, Mutex};

use axum::Router;
use axum::body::Bytes;
use axum::extract::{Query, State as Held};
use axum::http::{HeaderMap, HeaderValue, Method, Uri};
use axum::response::{IntoResponse, Response};
use axum::routing::{post, put};
use serde_json::{Map, Value, json};

use crate::common::{Served, Shared, bearer, header_text, json as answer, serve};

pub use auth::{ApiKey, Role};
pub use provisioning::TEAM_ID;
pub use release::Review;
pub use state::Knobs;
pub use testflight::{BetaReview, Processed};

use errors::{Outcome, Problem};
use render::{Ask, Tail};
use state::{Block, State};
use store::{date, res};
use write::{Done, Entity, Payload};

/// What the handlers hold.
#[derive(Clone)]
pub(crate) struct Core {
    shared: Shared,
    state: Arc<Mutex<State>>,
}

/// A running Apple stand-in.
#[derive(Clone)]
pub struct Apple {
    pub served: Served,
    state: Arc<Mutex<State>>,
}

/// What TestFlight counts for a build.
#[derive(Debug, Clone, Copy, Default)]
pub struct BetaUsage {
    pub installs: i64,
    pub sessions: i64,
    pub crashes: i64,
    pub invites: i64,
    pub feedback: i64,
}

impl Apple {
    pub async fn start() -> Self {
        let shared = Shared::default();
        let state = Arc::new(Mutex::new(State::default()));
        let core = Core {
            shared: shared.clone(),
            state: state.clone(),
        };
        let router = Router::new()
            .route("/stand-in/altool/upload", post(altool::upload))
            .route("/stand-in/altool/validate", post(altool::validate))
            .route(
                "/stand-in/screenshots/{id}/{part}",
                put(screenshots::receive),
            )
            .fallback(dispatch)
            .with_state(core);
        Self {
            served: serve(router, shared).await,
            state,
        }
    }

    fn now(&self) -> i64 {
        self.served.shared.clock.now()
    }

    /// The state, with everything time changes brought up to date.
    fn locked(&self) -> std::sync::MutexGuard<'_, State> {
        let mut state = self.state.lock().unwrap();
        let now = self.now();
        release::tick(&mut state.db, now);
        testflight::tick(&mut state.db, now);
        screenshots::tick(&mut state, now);
        state
    }

    /// Adds a team API key. Give Oore the returned key id, issuer id and
    /// private key.
    pub fn add_key(&self, key_id: &str, issuer_id: &str, role: Role) -> ApiKey {
        self.locked().keys.add(key_id, issuer_id, role)
    }

    /// Revokes a key: every request signed with it is a 401 from now on,
    /// and altool can no longer upload with it.
    pub fn revoke_key(&self, key_id: &str) {
        self.locked().keys.revoke(key_id);
    }

    /// How many requests a key may make in a rolling hour before 429.
    pub fn set_hourly_limit(&self, limit: u32) {
        self.locked().keys.hourly_limit = limit;
    }

    /// Changes behaviour Apple's documents leave open.
    pub fn set_knobs(&self, change: impl FnOnce(&mut Knobs)) {
        change(&mut self.locked().knobs);
    }

    /// Adds an app with its bundle ID, its App Info and an age rating with
    /// every question answered. Returns the app's id.
    pub fn add_app(&self, bundle_id: &str, name: &str) -> String {
        let mut state = self.locked();
        let db = &mut state.db;
        if db
            .find("bundleIds", |known| known.is("identifier", bundle_id))
            .is_none()
        {
            provisioning::add_bundle_id(db, bundle_id, name, "IOS");
        }
        let id = db.numeric();
        db.insert(
            "apps",
            res(
                id.clone(),
                json!({
                    "name": name,
                    "bundleId": bundle_id,
                    "sku": bundle_id,
                    "primaryLocale": "en-US",
                    "isOrEverWasMadeForKids": false,
                    "contentRightsDeclaration": "DOES_NOT_USE_THIRD_PARTY_CONTENT",
                }),
            ),
        );
        let info_id = db.uuid();
        let mut info = res(
            info_id.clone(),
            json!({ "state": "PREPARE_FOR_SUBMISSION", "appStoreState": "PREPARE_FOR_SUBMISSION" }),
        );
        info.one.insert("app".to_string(), id.clone());
        db.insert("appInfos", info);
        let mut answers = Map::new();
        for (question, shape) in &spec::spec().types["ageRatingDeclarations"].attributes {
            let answer = match (shape.json_type.as_deref(), &shape.allowed) {
                (Some("boolean"), _) => json!(false),
                (_, Some(allowed)) if allowed.iter().any(|one| one == "NONE") => json!("NONE"),
                _ => Value::Null,
            };
            answers.insert(question.clone(), answer);
        }
        let declaration_id = db.uuid();
        let mut declaration = res(declaration_id, Value::Object(answers));
        declaration.one.insert("appInfo".to_string(), info_id);
        db.insert("ageRatingDeclarations", declaration);
        id
    }

    /// Gives the app a version that is on the store, with a processed build
    /// and a complete listing. Returns the version's id.
    pub fn add_live_version(&self, app_id: &str, version: &str, build_number: &str) -> String {
        let now = self.now();
        let mut state = self.locked();
        let db = &mut state.db;
        let build = testflight::receive_build(db, app_id, version, build_number, now);
        testflight::finish_processing(db, &build, Processed::Valid).expect("a new build");
        db.get_mut("builds", &build)
            .expect("just made")
            .set("usesNonExemptEncryption", false);
        let id = db.uuid();
        let mut made = res(
            id.clone(),
            json!({
                "platform": "IOS",
                "versionString": version,
                "reviewType": "APP_STORE",
                "releaseType": "AFTER_APPROVAL",
                "earliestReleaseDate": null,
                "downloadable": true,
                "createdDate": date(now),
            }),
        );
        made.one.insert("app".to_string(), app_id.to_string());
        made.one.insert("build".to_string(), build);
        db.insert("appStoreVersions", made);
        drop(state);
        self.fill_listing(&id);
        let mut state = self.locked();
        release::release(&mut state.db, &id, now);
        for info in state.db.each_mut("appInfos") {
            if info.one("app") == Some(app_id) {
                info.set("state", "READY_FOR_DISTRIBUTION");
                info.set("appStoreState", "READY_FOR_SALE");
            }
        }
        id
    }

    /// Fills in everything App Review requires of a version's listing that
    /// is still empty: copyright, description, keywords, support URL,
    /// "What's New" (for an update) and the review contact. As if someone
    /// had prepared the version in App Store Connect.
    pub fn fill_listing(&self, version_id: &str) {
        let mut state = self.locked();
        let db = &mut state.db;
        let app = db
            .get("appStoreVersions", version_id)
            .expect("no such App Store version")
            .one("app")
            .map(str::to_string);
        let first = !db.all("appStoreVersions").iter().any(|version| {
            version.one("app") == app.as_deref()
                && (version.is("appVersionState", "READY_FOR_DISTRIBUTION")
                    || version.is("appVersionState", "REPLACED_WITH_NEW_VERSION"))
        });
        let version = db
            .get_mut("appStoreVersions", version_id)
            .expect("no such App Store version");
        if version.blank("copyright") {
            version.set("copyright", "2026 Stand-In Team");
        }
        let has_listing = db
            .pointing(
                "appStoreVersionLocalizations",
                "appStoreVersion",
                version_id,
            )
            .is_some();
        if !has_listing {
            release::add_localization(db, version_id, json!({ "locale": "en-US" }));
        }
        for localization in db.each_mut("appStoreVersionLocalizations") {
            if localization.one("appStoreVersion") != Some(version_id) {
                continue;
            }
            for (name, value) in [
                ("description", "An app that stands in for a real one."),
                ("keywords", "stand-in,test"),
                ("supportUrl", "https://example.com/support"),
            ] {
                if localization.blank(name) {
                    localization.set(name, value);
                }
            }
            if !first && localization.blank("whatsNew") {
                localization.set("whatsNew", "Bug fixes.");
            }
        }
        if db
            .pointing("appStoreReviewDetails", "appStoreVersion", version_id)
            .is_none()
        {
            let id = db.uuid();
            let mut detail = res(
                id,
                json!({
                    "contactFirstName": "Sam",
                    "contactLastName": "Tester",
                    "contactPhone": "+1 555 0100",
                    "contactEmail": "review@example.com",
                    "demoAccountRequired": false,
                }),
            );
            detail
                .one
                .insert("appStoreVersion".to_string(), version_id.to_string());
            db.insert("appStoreReviewDetails", detail);
        }
    }

    /// A build arrives, as if altool had uploaded it: it is listed and
    /// `PROCESSING`. Returns the build's id. Unlike the altool route, this
    /// checks nothing.
    pub fn receive_build(&self, app_id: &str, version: &str, build_number: &str) -> String {
        let now = self.now();
        testflight::receive_build(&mut self.locked().db, app_id, version, build_number, now)
    }

    /// Hides a build from every list, or shows it again. Apple lists a build
    /// some time after the upload ends.
    pub fn set_build_listed(&self, build_id: &str, listed: bool) {
        self.locked()
            .db
            .get_mut("builds", build_id)
            .expect("no such build")
            .set("_unlisted", !listed);
    }

    /// Apple finishes processing a build.
    pub fn finish_processing(&self, build_id: &str, outcome: Processed) {
        testflight::finish_processing(&mut self.locked().db, build_id, outcome)
            .expect("finish_processing");
    }

    /// The build expires now instead of after 90 days.
    pub fn expire_build(&self, build_id: &str) {
        testflight::expire(&mut self.locked().db, build_id).expect("expire_build");
    }

    /// Beta App Review decides about a build submitted for external testing.
    pub fn beta_review(&self, build_id: &str, verdict: BetaReview) {
        testflight::beta_review(&mut self.locked().db, build_id, verdict).expect("beta_review");
    }

    /// App Review takes a waiting submission up: `IN_REVIEW`.
    pub fn start_review(&self, submission_id: &str) {
        release::start_review(&mut self.locked().db, submission_id).expect("start_review");
    }

    /// App Review decides about a submission that is waiting or in review.
    pub fn review(&self, submission_id: &str, verdict: Review) {
        let now = self.now();
        release::review(&mut self.locked().db, submission_id, &verdict, now).expect("review");
    }

    /// Moves a version's running phased release on by whole days without
    /// moving the clock. After day 7 it is `COMPLETE`.
    pub fn advance_phased_release(&self, version_id: &str, days: u32) {
        let mut state = self.state.lock().unwrap();
        for phased in state.db.each_mut("appStoreVersionPhasedReleases") {
            if phased.one("appStoreVersion") == Some(version_id) {
                phased.set(
                    "_started",
                    phased.int("_started") - i64::from(days) * 24 * 3600,
                );
            }
        }
    }

    /// Plants a reason App Review's checks refuse every version of the app,
    /// such as missing screenshots. It shows up among the associated errors
    /// when the version is added to a submission.
    pub fn block_submission(&self, app_id: &str, path: &str, code: &str, detail: &str) {
        self.locked()
            .blocks
            .entry(app_id.to_string())
            .or_default()
            .push(Block {
                path: path.to_string(),
                code: code.to_string(),
                detail: detail.to_string(),
            });
    }

    pub fn clear_submission_blocks(&self, app_id: &str) {
        self.locked().blocks.remove(app_id);
    }

    /// Leaves an age rating question of the app unanswered (`None`) or
    /// answers it.
    pub fn set_age_rating_answer(&self, app_id: &str, question: &str, answer: Option<Value>) {
        let mut state = self.locked();
        let info = state
            .db
            .pointing("appInfos", "app", app_id)
            .expect("no such app")
            .id
            .clone();
        for declaration in state.db.each_mut("ageRatingDeclarations") {
            if declaration.one("appInfo") == Some(info.as_str()) {
                declaration.set(question, answer.clone().unwrap_or(Value::Null));
            }
        }
    }

    /// Adds a TestFlight group. Returns its id.
    pub fn add_beta_group(
        &self,
        app_id: &str,
        name: &str,
        internal: bool,
        all_builds: bool,
    ) -> String {
        let now = self.now();
        let attrs = json!({
            "name": name,
            "isInternalGroup": internal,
            "hasAccessToAllBuilds": all_builds,
        });
        testflight::add_group(
            &mut self.locked().db,
            app_id,
            attrs.as_object().expect("an object"),
            now,
        )
    }

    /// Adds a tester to groups. Returns the tester's id.
    pub fn add_tester(&self, email: &str, group_ids: &[&str]) -> String {
        let mut state = self.locked();
        let id = testflight::add_tester(&mut state.db, email, "", "");
        for group in group_ids {
            testflight::link_group_testers(&mut state.db, group, std::slice::from_ref(&id), true)
                .expect("no such beta group");
        }
        id
    }

    /// Sets what TestFlight counts for a build.
    pub fn set_beta_usage(&self, build_id: &str, usage: BetaUsage) {
        let now = self.now();
        let values = json!({
            "installCount": usage.installs,
            "sessionCount": usage.sessions,
            "crashCount": usage.crashes,
            "inviteCount": usage.invites,
            "feedbackCount": usage.feedback,
        });
        let point =
            json!({ "start": date(now - 7 * 24 * 3600), "end": date(now), "values": values });
        self.locked()
            .usage
            .insert(build_id.to_string(), json!([{ "dataPoints": [point] }]));
    }

    /// Sets the power and performance metrics of an app or a build, in
    /// Apple's `xcode-metrics` format.
    pub fn set_perf_power_metrics(&self, app_or_build_id: &str, metrics: Value) {
        self.locked()
            .perf
            .insert(app_or_build_id.to_string(), metrics);
    }

    /// Adds a bundle ID for a platform: `IOS`, `MAC_OS` or `UNIVERSAL`.
    /// Returns its resource id.
    pub fn add_bundle_id(&self, identifier: &str, name: &str, platform: &str) -> String {
        provisioning::add_bundle_id(&mut self.locked().db, identifier, name, platform)
    }

    /// Adds a certificate the team already holds. `content` is the
    /// certificate as Apple sends it: base64 of its DER. Returns its id.
    pub fn add_certificate(
        &self,
        certificate_type: &str,
        content: &str,
        serial_number: &str,
    ) -> String {
        let expires = self.now() + 365 * 24 * 3600;
        provisioning::add_certificate(
            &mut self.locked().db,
            certificate_type,
            content,
            Some(serial_number),
            expires,
        )
    }

    /// Registers a device. Returns its id.
    pub fn add_device(&self, name: &str, udid: &str) -> String {
        let now = self.now();
        provisioning::add_device(&mut self.locked().db, name, udid, "IOS", now)
    }

    /// Adds a profile. Returns its id.
    pub fn add_profile(
        &self,
        name: &str,
        profile_type: &str,
        bundle_id: &str,
        certificate_ids: &[&str],
        device_ids: &[&str],
    ) -> String {
        let now = self.now();
        let attrs = json!({ "name": name, "profileType": profile_type });
        let owned = |ids: &[&str]| ids.iter().map(|id| id.to_string()).collect::<Vec<_>>();
        provisioning::add_profile(
            &mut self.locked().db,
            attrs.as_object().expect("an object"),
            bundle_id,
            &owned(certificate_ids),
            &owned(device_ids),
            now,
        )
    }

    /// Adds a person of the team, with roles such as `ADMIN` or `DEVELOPER`.
    pub fn add_user(&self, username: &str, roles: &[&str]) -> String {
        let mut state = self.locked();
        let id = state.db.uuid();
        state.db.insert(
            "users",
            res(
                id,
                json!({
                    "username": username,
                    "firstName": "Stand",
                    "lastName": "In",
                    "roles": roles,
                    "allAppsVisible": true,
                    "provisioningAllowed": true,
                }),
            ),
        )
    }

    /// One resource as the stand-in holds it: `id`, `attributes` and, under
    /// `relationships`, the ids it points to.
    pub fn resource(&self, kind: &str, id: &str) -> Option<Value> {
        self.locked().db.get(kind, id).map(snapshot)
    }

    /// Every resource of a kind, oldest first.
    pub fn resources(&self, kind: &str) -> Vec<Value> {
        self.locked().db.all(kind).iter().map(snapshot).collect()
    }

    /// The `appVersionState` of a version.
    pub fn version_state(&self, version_id: &str) -> String {
        self.locked()
            .db
            .get("appStoreVersions", version_id)
            .expect("no such App Store version")
            .text("appVersionState")
    }

    /// The id of the app's version with this version string.
    pub fn find_version(&self, app_id: &str, version: &str) -> Option<String> {
        self.locked()
            .db
            .find("appStoreVersions", |known| {
                known.one("app") == Some(app_id) && known.is("versionString", version)
            })
            .map(|known| known.id.clone())
    }

    /// The id of an uploaded build.
    pub fn find_build(&self, app_id: &str, version: &str, build_number: &str) -> Option<String> {
        let state = self.locked();
        let db = &state.db;
        db.find("builds", |build| {
            build.one("app") == Some(app_id)
                && build.is("version", build_number)
                && build
                    .one("preReleaseVersion")
                    .and_then(|id| db.get("preReleaseVersions", id))
                    .is_some_and(|train| train.is("version", version))
        })
        .map(|build| build.id.clone())
    }

    /// The version's "What's New" in a language.
    pub fn whats_new(&self, version_id: &str, locale: &str) -> Option<String> {
        self.locked()
            .db
            .find("appStoreVersionLocalizations", |known| {
                known.one("appStoreVersion") == Some(version_id) && known.is("locale", locale)
            })
            .and_then(|known| known.str("whatsNew").map(str::to_string))
    }

    /// The version's screenshots of one display type in a language, in the
    /// order shown: each file name with its `assetDeliveryState`.
    pub fn screenshots(
        &self,
        version_id: &str,
        locale: &str,
        display_type: &str,
    ) -> Vec<(String, String)> {
        screenshots::shown(&self.locked().db, version_id, locale, display_type)
    }

    /// Makes Apple's processing of every screenshot with this file name
    /// fail, or work again with no reason.
    pub fn fail_screenshot(&self, file_name: &str, reason: Option<&str>) {
        let mut state = self.locked();
        match reason {
            Some(reason) => state
                .bad_screenshots
                .insert(file_name.to_string(), reason.to_string()),
            None => state.bad_screenshots.remove(file_name),
        };
    }

    /// The version's phased release, as [`Apple::resource`] gives it.
    pub fn phased_release(&self, version_id: &str) -> Option<Value> {
        self.locked()
            .db
            .pointing(
                "appStoreVersionPhasedReleases",
                "appStoreVersion",
                version_id,
            )
            .map(snapshot)
    }

    /// The app's review submissions, oldest first.
    pub fn submissions(&self, app_id: &str) -> Vec<Value> {
        self.locked()
            .db
            .all("reviewSubmissions")
            .iter()
            .filter(|submission| submission.one("app") == Some(app_id))
            .map(snapshot)
            .collect()
    }
}

fn snapshot(res: &store::Res) -> Value {
    let attributes: Map<String, Value> = res
        .attrs
        .iter()
        .filter(|(name, _)| !name.starts_with('_'))
        .map(|(name, value)| (name.clone(), value.clone()))
        .collect();
    let mut relationships = Map::new();
    for (name, id) in &res.one {
        relationships.insert(name.clone(), json!(id));
    }
    for (name, ids) in &res.many {
        relationships.insert(name.clone(), json!(ids));
    }
    json!({ "id": res.id, "attributes": attributes, "relationships": relationships })
}

/// Whether the caller takes one of the media types an operation answers in.
/// "The request cannot be accepted because the Accept header requires a
/// media type the API does not support. The response in this case is in
/// plain text, not JSON."
fn accepts(headers: &HeaderMap, media: &[String]) -> bool {
    let Some(accept) = header_text(headers, "accept") else {
        return true;
    };
    accept.split(',').any(|range| {
        let range = range.split(';').next().unwrap_or_default().trim();
        range == "*/*"
            || media.iter().any(|one| {
                one == range
                    || range
                        .strip_suffix("/*")
                        .is_some_and(|kind| one.starts_with(kind))
            })
    })
}

async fn dispatch(
    Held(core): Held<Core>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let now = core.shared.clock.now();
    let query: Vec<(String, String)> = Query::try_from_uri(&uri)
        .map(|Query(pairs)| pairs)
        .unwrap_or_default();
    let host = header_text(&headers, "host").unwrap_or_else(|| "127.0.0.1".to_string());
    let origin = format!("http://{host}");
    let path = uri.path();
    let mut state = core.state.lock().unwrap();
    release::tick(&mut state.db, now);
    testflight::tick(&mut state.db, now);
    screenshots::tick(&mut state, now);
    state.origin.clone_from(&origin);
    let caller = match state.keys.verify(
        bearer(&headers).as_deref(),
        now,
        method.as_str(),
        path,
        &query,
    ) {
        Ok(caller) => caller,
        Err(problem) => return problem.response(),
    };
    let (rate, counted) = state.keys.count(&caller.key_id, now);
    let ask = Ask {
        origin: &origin,
        path,
        raw_query: uri.query().unwrap_or_default(),
        query: &query,
    };
    let mut response = match counted
        .and_then(|()| serve_api(&mut state, now, &caller, &method, &ask, &headers, &body))
    {
        Ok(response) => response,
        Err(problem) => problem.response(),
    };
    if let Ok(rate) = HeaderValue::try_from(rate) {
        response.headers_mut().insert("x-rate-limit", rate);
    }
    response
}

fn serve_api(
    state: &mut State,
    now: i64,
    caller: &auth::Caller,
    method: &Method,
    ask: &Ask,
    headers: &HeaderMap,
    body: &[u8],
) -> Outcome<Response> {
    let segments: Vec<&str> = ask.path.trim_matches('/').split('/').collect();
    let (kind, id, template, tail) = match segments.as_slice() {
        ["v1", kind] => (*kind, None, format!("/v1/{kind}"), Tail::None),
        ["v1", kind, id] => (*kind, Some(*id), format!("/v1/{kind}/{{id}}"), Tail::None),
        ["v1", kind, id, name] => (
            *kind,
            Some(*id),
            format!("/v1/{kind}/{{id}}/{name}"),
            Tail::Related(name),
        ),
        ["v1", kind, id, "relationships", name] => (
            *kind,
            Some(*id),
            format!("/v1/{kind}/{{id}}/relationships/{name}"),
            Tail::Linkage(name),
        ),
        ["v1", kind, id, "metrics", name] => (
            *kind,
            Some(*id),
            format!("/v1/{kind}/{{id}}/metrics/{name}"),
            Tail::Related(name),
        ),
        _ => return Err(errors::path_error(ask.path)),
    };
    let known = spec::spec();
    let key = format!("{method} {template}");
    let Some(op) = known.ops.get(&key) else {
        let other_method = known.ops.keys().any(|known| {
            known
                .split_once(' ')
                .is_some_and(|(_, path)| path == template)
        });
        return Err(if other_method {
            errors::method_not_allowed()
        } else if known.kinds.iter().any(|known| known == kind) {
            errors::not_covered(&key)
        } else {
            errors::path_error(ask.path)
        });
    };
    auth::permit(caller.role, method.as_str(), kind)?;
    if !op.media.is_empty() && !accepts(headers, &op.media) {
        return Ok((axum::http::StatusCode::NOT_ACCEPTABLE, "Not Acceptable").into_response());
    }
    render::check_query(op, ask.query)?;
    if let Some(id) = id
        && state.db.get(kind, id).is_none()
    {
        return Err(errors::not_found(kind, id));
    }
    if *method == Method::GET {
        let document = match (template.as_str(), id) {
            ("/v1/apps/{id}/perfPowerMetrics" | "/v1/builds/{id}/perfPowerMetrics", Some(id)) => {
                return Ok(metrics(state, ask, id));
            }
            ("/v1/builds/{id}/metrics/betaBuildUsages", Some(id)) => json!({
                "data": state.usage.get(id).cloned().unwrap_or_else(|| json!([])),
                "links": { "self": format!("{}{}", ask.origin, ask.path) },
                "meta": { "paging": { "total": usize::from(state.usage.contains_key(id)), "limit": 50 } },
            }),
            _ => render::get(state, ask, op, kind, id, tail)?,
        };
        return Ok(answer(200, document));
    }
    let payload = match &op.body {
        None => None,
        Some(shape) => {
            // "Make sure the Content-Type header in the request is
            // application/json."
            let typed = header_text(headers, "content-type")
                .is_some_and(|kind| kind.to_ascii_lowercase().starts_with("application/json"));
            if !typed {
                return Err(Problem::new(
                    415,
                    "UNSUPPORTED_MEDIA_TYPE",
                    "The request entity has a media type the API does not understand",
                    "The Content-Type of the request must be application/json",
                ));
            }
            Some(write::parse(shape, body, id)?)
        }
    };
    let done = change(state, now, &key, id.unwrap_or_default(), payload)?;
    let (status, made_kind, made_id) = match done {
        Done::Gone => return Ok(axum::http::StatusCode::NO_CONTENT.into_response()),
        Done::Made(kind, id) => (201, kind, id),
        Done::Changed(kind, id) => (200, kind, id),
    };
    // Answer with the resource as a read would show it.
    release::tick(&mut state.db, now);
    testflight::tick(&mut state.db, now);
    let made_path = format!("/v1/{made_kind}/{made_id}");
    let made_ask = Ask {
        origin: ask.origin,
        path: &made_path,
        raw_query: "",
        query: &[],
    };
    let made = state
        .db
        .get(made_kind, &made_id)
        .ok_or_else(|| errors::not_found(made_kind, &made_id))?;
    let document = render::View::new(state, &made_ask).one(made_kind, made);
    let mut response = answer(status, document);
    // "The location header contains the created resource's URI."
    if status == 201
        && let Ok(location) = HeaderValue::try_from(format!("{}{made_path}", ask.origin))
    {
        response.headers_mut().insert("location", location);
    }
    Ok(response)
}

/// Power and performance metrics in the `xcode-metrics` format, narrowed to
/// the metric types asked for:
/// <https://developer.apple.com/documentation/appstoreconnectapi/get-v1-apps-_id_-perfpowermetrics>.
fn metrics(state: &State, ask: &Ask, id: &str) -> Response {
    let mut document = state
        .perf
        .get(id)
        .cloned()
        .unwrap_or_else(|| json!({ "version": "1.0", "productData": [] }));
    let wanted: Vec<&str> = ask
        .query
        .iter()
        .filter(|(name, _)| name == "filter[metricType]")
        .flat_map(|(_, value)| value.split(','))
        .collect();
    if !wanted.is_empty() {
        for product in document["productData"].as_array_mut().into_iter().flatten() {
            if let Some(categories) = product["metricCategories"].as_array_mut() {
                categories.retain(|category| {
                    category["identifier"]
                        .as_str()
                        .is_some_and(|name| wanted.contains(&name))
                });
            }
        }
    }
    let mut response = answer(200, document);
    response.headers_mut().insert(
        "content-type",
        HeaderValue::from_static("application/vnd.apple.xcode-metrics+json"),
    );
    response
}

/// Carries out a write whose path and entity already passed Apple's schema.
fn change(
    state: &mut State,
    now: i64,
    key: &str,
    id: &str,
    payload: Option<Payload>,
) -> Outcome<Done> {
    let none = Entity::default();
    let (entity, linked): (&Entity, &[String]) = match &payload {
        Some(Payload::Entity(entity)) => (entity, &[]),
        Some(Payload::Linkage(ids)) => (&none, ids),
        None => (&none, &[]),
    };
    match key {
        "POST /v1/appStoreVersions" => release::create_version(state, now, entity),
        "PATCH /v1/appStoreVersions/{id}" => release::update_version(state, now, id, entity),
        "DELETE /v1/appStoreVersions/{id}" => release::delete_version(state, id),
        "PATCH /v1/appStoreVersions/{id}/relationships/build" => {
            let build = linked.first().map(String::as_str).unwrap_or_default();
            release::attach_build(&mut state.db, id, build).map(|()| Done::Gone)
        }
        "POST /v1/appStoreVersionLocalizations" => release::create_localization(state, entity),
        "PATCH /v1/appStoreVersionLocalizations/{id}" => {
            release::update_localization(state, id, entity)
        }
        "DELETE /v1/appStoreVersionLocalizations/{id}" => release::delete_localization(state, id),
        "POST /v1/appScreenshotSets" => screenshots::create_set(state, entity),
        "DELETE /v1/appScreenshotSets/{id}" => screenshots::delete_set(state, id),
        "PATCH /v1/appScreenshotSets/{id}/relationships/appScreenshots" => {
            screenshots::reorder(state, id, linked)
        }
        "POST /v1/appScreenshots" => screenshots::create(state, entity),
        "PATCH /v1/appScreenshots/{id}" => screenshots::update(state, now, id, entity),
        "DELETE /v1/appScreenshots/{id}" => screenshots::delete(state, id),
        "POST /v1/appStoreReviewDetails" => release::create_review_detail(state, entity),
        "PATCH /v1/appStoreReviewDetails/{id}" => release::update_review_detail(state, id, entity),
        "POST /v1/appStoreVersionPhasedReleases" => release::create_phased(state, entity),
        "PATCH /v1/appStoreVersionPhasedReleases/{id}" => {
            release::update_phased(state, now, id, entity)
        }
        "DELETE /v1/appStoreVersionPhasedReleases/{id}" => release::delete_phased(state, id),
        "POST /v1/appStoreVersionReleaseRequests" => release::release_request(state, now, entity),
        "POST /v1/reviewSubmissions" => release::create_submission(state, entity),
        "PATCH /v1/reviewSubmissions/{id}" => release::update_submission(state, now, id, entity),
        "POST /v1/reviewSubmissionItems" => release::create_item(state, entity),
        "PATCH /v1/reviewSubmissionItems/{id}" => release::update_item(state, id, entity),
        "DELETE /v1/reviewSubmissionItems/{id}" => release::delete_item(state, id),
        "PATCH /v1/ageRatingDeclarations/{id}" => release::update_age_rating(state, id, entity),
        "PATCH /v1/builds/{id}" => testflight::update_build(state, id, entity),
        "POST /v1/builds/{id}/relationships/betaGroups" => {
            testflight::link_build_groups(&mut state.db, id, linked, true)
        }
        "DELETE /v1/builds/{id}/relationships/betaGroups" => {
            testflight::link_build_groups(&mut state.db, id, linked, false)
        }
        "POST /v1/betaGroups" => testflight::create_group(state, now, entity),
        "PATCH /v1/betaGroups/{id}" => testflight::update_group(state, id, entity),
        "DELETE /v1/betaGroups/{id}" => testflight::delete_group(state, id),
        "POST /v1/betaGroups/{id}/relationships/builds" => {
            testflight::link_group_builds(&mut state.db, id, linked, true)
        }
        "DELETE /v1/betaGroups/{id}/relationships/builds" => {
            testflight::link_group_builds(&mut state.db, id, linked, false)
        }
        "POST /v1/betaGroups/{id}/relationships/betaTesters" => {
            testflight::link_group_testers(&mut state.db, id, linked, true)
        }
        "DELETE /v1/betaGroups/{id}/relationships/betaTesters" => {
            testflight::link_group_testers(&mut state.db, id, linked, false)
        }
        "POST /v1/betaTesters" => testflight::create_tester(state, entity),
        "DELETE /v1/betaTesters/{id}" => testflight::delete_tester(state, id),
        "POST /v1/betaBuildLocalizations" => testflight::create_build_localization(state, entity),
        "PATCH /v1/betaBuildLocalizations/{id}" => {
            testflight::update_build_localization(state, id, entity)
        }
        "DELETE /v1/betaBuildLocalizations/{id}" => {
            state.db.remove("betaBuildLocalizations", id);
            Ok(Done::Gone)
        }
        "POST /v1/betaAppReviewSubmissions" => {
            testflight::create_beta_submission(state, now, entity)
        }
        "PATCH /v1/buildBetaDetails/{id}" => testflight::update_beta_detail(state, id, entity),
        "POST /v1/certificates" => provisioning::create_certificate(state, now, entity),
        "DELETE /v1/certificates/{id}" => provisioning::delete_certificate(state, id),
        "POST /v1/profiles" => provisioning::create_profile(state, now, entity),
        "DELETE /v1/profiles/{id}" => provisioning::delete_profile(state, id),
        "POST /v1/devices" => provisioning::create_device(state, now, entity),
        "PATCH /v1/devices/{id}" => provisioning::update_device(state, id, entity),
        "POST /v1/bundleIds" => provisioning::create_bundle_id(state, entity),
        "PATCH /v1/bundleIds/{id}" => provisioning::update_bundle_id(state, id, entity),
        "DELETE /v1/bundleIds/{id}" => provisioning::delete_bundle_id(state, id),
        "POST /v1/bundleIdCapabilities" => provisioning::create_capability(state, entity),
        "PATCH /v1/bundleIdCapabilities/{id}" => provisioning::update_capability(state, id, entity),
        "DELETE /v1/bundleIdCapabilities/{id}" => provisioning::delete_capability(state, id),
        other => Err(errors::not_covered(other)),
    }
}

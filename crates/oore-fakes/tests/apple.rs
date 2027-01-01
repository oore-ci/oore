//! The Apple stand-in, driven over HTTP as Apple's documents say a client
//! drives App Store Connect.
#![cfg(feature = "apple")]

use std::time::Duration;

use jsonwebtoken::{Algorithm, EncodingKey, Header};
use oore_fakes::apple::{ApiKey, Apple, BetaReview, BetaUsage, Processed, Review, Role};
use oore_fakes::keys;
use reqwest::Method;
use serde_json::{Value, json};

const ISSUER: &str = "57246542-96fe-1a63-e053-0824d011072a";

/// A caller with one API key.
struct Caller {
    http: reqwest::Client,
    url: String,
    key: ApiKey,
    now: i64,
}

impl Caller {
    fn new(apple: &Apple, key_id: &str, role: Role) -> Self {
        Self {
            http: reqwest::Client::new(),
            url: apple.served.url.clone(),
            key: apple.add_key(key_id, ISSUER, role),
            now: apple.served.shared.clock.now(),
        }
    }

    /// A token as Apple documents it, with `claims` laid over the usual ones.
    fn token_with(&self, claims: Value) -> String {
        let mut payload = json!({
            "iss": self.key.issuer_id,
            "iat": self.now,
            "exp": self.now + 600,
            "aud": "appstoreconnect-v1",
        });
        for (name, value) in claims.as_object().unwrap() {
            payload[name] = value.clone();
        }
        let mut header = Header::new(Algorithm::ES256);
        header.kid = Some(self.key.key_id.clone());
        let key = EncodingKey::from_ec_pem(keys::APPLE_API_KEY_PRIVATE.as_bytes()).unwrap();
        jsonwebtoken::encode(&header, &payload, &key).unwrap()
    }

    async fn send(
        &self,
        method: Method,
        path: &str,
        token: Option<&str>,
        body: Option<Value>,
    ) -> reqwest::Response {
        let url = if path.starts_with("http") {
            path.to_string()
        } else {
            format!("{}{path}", self.url)
        };
        let mut request = self.http.request(method, url);
        if let Some(token) = token {
            request = request.bearer_auth(token);
        }
        if let Some(body) = body {
            request = request.json(&body);
        }
        request.send().await.unwrap()
    }

    async fn call(&self, method: Method, path: &str, body: Option<Value>) -> (u16, Value) {
        let token = self.token_with(json!({}));
        let response = self.send(method, path, Some(&token), body).await;
        let status = response.status().as_u16();
        (status, response.json().await.unwrap_or(Value::Null))
    }

    async fn get(&self, path: &str) -> (u16, Value) {
        self.call(Method::GET, path, None).await
    }

    async fn post(&self, path: &str, body: Value) -> (u16, Value) {
        self.call(Method::POST, path, Some(body)).await
    }

    async fn patch(&self, path: &str, body: Value) -> (u16, Value) {
        self.call(Method::PATCH, path, Some(body)).await
    }

    async fn delete(&self, path: &str) -> (u16, Value) {
        self.call(Method::DELETE, path, None).await
    }

    /// Creates a resource and returns its id.
    async fn create(&self, kind: &str, attributes: Value, relationships: Value) -> String {
        let (status, made) = self
            .post(
                &format!("/v1/{kind}"),
                entity(kind, None, attributes, relationships),
            )
            .await;
        assert_eq!(status, 201, "creating {kind}: {made}");
        made["data"]["id"].as_str().unwrap().to_string()
    }

    async fn set(&self, kind: &str, id: &str, attributes: Value) -> (u16, Value) {
        self.patch(
            &format!("/v1/{kind}/{id}"),
            entity(kind, Some(id), attributes, json!({})),
        )
        .await
    }

    async fn altool(
        &self,
        action: &str,
        bundle_id: &str,
        version: &str,
        build_number: &str,
    ) -> (String, Value) {
        let response = self
            .http
            .post(format!("{}/stand-in/altool/{action}", self.url))
            .json(&json!({
                "bundle_id": bundle_id,
                "version": version,
                "build_number": build_number,
                "key_id": self.key.key_id,
                "issuer_id": self.key.issuer_id,
            }))
            .send()
            .await
            .unwrap();
        let exit = response.headers()["x-altool-exit-code"]
            .to_str()
            .unwrap()
            .to_string();
        (exit, response.json().await.unwrap())
    }
}

fn entity(kind: &str, id: Option<&str>, attributes: Value, relationships: Value) -> Value {
    let mut data =
        json!({ "type": kind, "attributes": attributes, "relationships": relationships });
    if let Some(id) = id {
        data["id"] = json!(id);
    }
    json!({ "data": data })
}

fn to(kind: &str, id: &str) -> Value {
    json!({ "data": { "type": kind, "id": id } })
}

fn code(answer: &Value) -> &str {
    answer["errors"][0]["code"].as_str().unwrap_or_default()
}

fn detail(answer: &Value) -> &str {
    answer["errors"][0]["detail"].as_str().unwrap_or_default()
}

/// An app with 1.0 (1) on the store, and a caller who manages it.
async fn live_app() -> (Apple, Caller, String) {
    let apple = Apple::start().await;
    let caller = Caller::new(&apple, "MANAGER001", Role::AppManager);
    let app = apple.add_app("com.example.app", "Example");
    apple.add_live_version(&app, "1.0", "1");
    (apple, caller, app)
}

/// A processed build of `version` with its export compliance answered.
fn ready_build(apple: &Apple, app: &str, version: &str, build_number: &str) -> String {
    let build = apple.receive_build(app, version, build_number);
    apple.finish_processing(&build, Processed::Valid);
    build
}

/// A new version with a build and a complete listing, ready to submit.
async fn ready_version(
    apple: &Apple,
    caller: &Caller,
    app: &str,
    version: &str,
    build_number: &str,
) -> String {
    let build = ready_build(apple, app, version, build_number);
    let (status, _) = caller
        .set(
            "builds",
            &build,
            json!({ "usesNonExemptEncryption": false }),
        )
        .await;
    assert_eq!(status, 200);
    let id = caller
        .create(
            "appStoreVersions",
            json!({ "platform": "IOS", "versionString": version }),
            json!({ "app": to("apps", app), "build": to("builds", &build) }),
        )
        .await;
    apple.fill_listing(&id);
    id
}

/// Puts a version in a new submission and submits it.
async fn submit(caller: &Caller, app: &str, version: &str) -> String {
    let submission = caller
        .create(
            "reviewSubmissions",
            json!({ "platform": "IOS" }),
            json!({ "app": to("apps", app) }),
        )
        .await;
    caller
        .create(
            "reviewSubmissionItems",
            json!({}),
            json!({
                "reviewSubmission": to("reviewSubmissions", &submission),
                "appStoreVersion": to("appStoreVersions", version),
            }),
        )
        .await;
    let (status, answer) = caller
        .set(
            "reviewSubmissions",
            &submission,
            json!({ "submitted": true }),
        )
        .await;
    assert_eq!(status, 200, "{answer}");
    submission
}

#[tokio::test]
async fn a_release_runs_from_upload_to_a_finished_phased_release() {
    let (apple, caller, app) = live_app().await;
    let live = apple.find_version(&app, "1.0").unwrap();

    let (exit, printed) = caller.altool("upload", "com.example.app", "1.1", "7").await;
    assert_eq!(exit, "0", "{printed}");
    assert!(
        printed["success-message"]
            .as_str()
            .unwrap()
            .starts_with("No errors uploading")
    );
    let (_, builds) = caller
        .get(&format!(
            "/v1/builds?filter[app]={app}&filter[version]=7&filter[preReleaseVersion.version]=1.1&filter[preReleaseVersion.platform]=IOS&fields[builds]=version,processingState,usesNonExemptEncryption&limit=1"
        ))
        .await;
    let build = builds["data"][0]["id"].as_str().unwrap().to_string();
    assert_eq!(
        builds["data"][0]["attributes"],
        json!({ "version": "7", "processingState": "PROCESSING", "usesNonExemptEncryption": null })
    );

    apple.finish_processing(&build, Processed::Valid);
    let (_, beta) = caller
        .get(&format!("/v1/builds/{build}/buildBetaDetail"))
        .await;
    assert_eq!(
        beta["data"]["attributes"]["internalBuildState"],
        "MISSING_EXPORT_COMPLIANCE"
    );
    let (status, _) = caller
        .set(
            "builds",
            &build,
            json!({ "usesNonExemptEncryption": false }),
        )
        .await;
    assert_eq!(status, 200);

    let version = caller
        .create(
            "appStoreVersions",
            json!({ "platform": "IOS", "versionString": "1.1", "releaseType": "MANUAL" }),
            json!({ "app": to("apps", &app) }),
        )
        .await;
    assert_eq!(apple.version_state(&version), "PREPARE_FOR_SUBMISSION");
    // The listing of 1.0 came along, without its "What's New".
    let (_, listing) = caller
        .get(&format!("/v1/appStoreVersions/{version}/appStoreVersionLocalizations?fields[appStoreVersionLocalizations]=locale,whatsNew,description"))
        .await;
    let localization = &listing["data"][0];
    assert_eq!(localization["attributes"]["whatsNew"], Value::Null);
    assert!(localization["attributes"]["description"].is_string());
    let (status, _) = caller
        .set(
            "appStoreVersionLocalizations",
            localization["id"].as_str().unwrap(),
            json!({ "whatsNew": "Faster." }),
        )
        .await;
    assert_eq!(status, 200);
    let (status, _) = caller
        .patch(
            &format!("/v1/appStoreVersions/{version}/relationships/build"),
            to("builds", &build),
        )
        .await;
    assert_eq!(status, 204);
    let phased = caller
        .create(
            "appStoreVersionPhasedReleases",
            json!({ "phasedReleaseState": "INACTIVE" }),
            json!({ "appStoreVersion": to("appStoreVersions", &version) }),
        )
        .await;

    let submission = submit(&caller, &app, &version).await;
    assert_eq!(apple.version_state(&version), "WAITING_FOR_REVIEW");
    apple.start_review(&submission);
    let (_, seen) = caller
        .get(&format!(
            "/v1/appStoreVersions/{version}?fields[appStoreVersions]=appStoreState,appVersionState"
        ))
        .await;
    assert_eq!(
        seen["data"]["attributes"],
        json!({ "appStoreState": "IN_REVIEW", "appVersionState": "IN_REVIEW" })
    );
    // A version with App Review can not be changed.
    let (status, locked) = caller
        .set(
            "appStoreVersions",
            &version,
            json!({ "versionString": "1.2" }),
        )
        .await;
    assert_eq!((status, code(&locked)), (409, "STATE_ERROR"));

    apple.review(&submission, Review::Approve);
    assert_eq!(apple.version_state(&version), "PENDING_DEVELOPER_RELEASE");
    assert_eq!(apple.version_state(&live), "READY_FOR_DISTRIBUTION");
    caller
        .create(
            "appStoreVersionReleaseRequests",
            json!({}),
            json!({ "appStoreVersion": to("appStoreVersions", &version) }),
        )
        .await;
    let (_, seen) = caller.get(&format!("/v1/appStoreVersions/{version}")).await;
    assert_eq!(
        seen["data"]["attributes"]["appStoreState"],
        "READY_FOR_SALE"
    );
    assert_eq!(
        seen["data"]["attributes"]["appVersionState"],
        "READY_FOR_DISTRIBUTION"
    );
    assert_eq!(apple.version_state(&live), "REPLACED_WITH_NEW_VERSION");

    let path = format!("/v1/appStoreVersions/{version}/appStoreVersionPhasedRelease");
    let (_, running) = caller.get(&path).await;
    assert_eq!(
        running["data"]["attributes"]["phasedReleaseState"],
        "ACTIVE"
    );
    assert_eq!(running["data"]["attributes"]["currentDayNumber"], 1);
    apple.advance_phased_release(&version, 2);
    let (status, _) = caller
        .set(
            "appStoreVersionPhasedReleases",
            &phased,
            json!({ "phasedReleaseState": "PAUSED" }),
        )
        .await;
    assert_eq!(status, 200);
    // A paused release stays on its day however long the pause.
    apple
        .served
        .shared
        .clock
        .advance(Duration::from_secs(3 * 24 * 3600));
    let caller = Caller {
        now: apple.served.shared.clock.now(),
        ..caller
    };
    let (_, paused) = caller.get(&path).await;
    assert_eq!(paused["data"]["attributes"]["currentDayNumber"], 3);
    assert_eq!(paused["data"]["attributes"]["totalPauseDuration"], 3);
    caller
        .set(
            "appStoreVersionPhasedReleases",
            &phased,
            json!({ "phasedReleaseState": "ACTIVE" }),
        )
        .await;
    apple.advance_phased_release(&version, 5);
    let (_, done) = caller.get(&path).await;
    assert_eq!(done["data"]["attributes"]["phasedReleaseState"], "COMPLETE");
    let (status, over) = caller
        .set(
            "appStoreVersionPhasedReleases",
            &phased,
            json!({ "phasedReleaseState": "PAUSED" }),
        )
        .await;
    assert_eq!((status, code(&over)), (409, "STATE_ERROR"));
}

#[tokio::test]
async fn a_version_that_is_not_ready_is_refused_with_every_reason() {
    let (apple, caller, app) = live_app().await;
    let version = caller
        .create(
            "appStoreVersions",
            json!({ "platform": "IOS", "versionString": "1.1" }),
            json!({ "app": to("apps", &app) }),
        )
        .await;
    apple.block_submission(
        &app,
        "/v1/appScreenshotSets/9",
        "ENTITY_ERROR.RELATIONSHIP.REQUIRED",
        "You must upload screenshots for 6.9-inch iPhone displays.",
    );
    apple.set_age_rating_answer(&app, "gambling", None);
    let submission = caller
        .create(
            "reviewSubmissions",
            json!({ "platform": "IOS" }),
            json!({ "app": to("apps", &app) }),
        )
        .await;
    let item = entity(
        "reviewSubmissionItems",
        None,
        json!({}),
        json!({
            "reviewSubmission": to("reviewSubmissions", &submission),
            "appStoreVersion": to("appStoreVersions", &version),
        }),
    );
    let (status, refused) = caller.post("/v1/reviewSubmissionItems", item.clone()).await;
    assert_eq!(
        (status, code(&refused)),
        (409, "STATE_ERROR.ENTITY_STATE_INVALID")
    );
    let reasons = refused["errors"][0]["meta"]["associatedErrors"]
        .as_object()
        .unwrap();
    let about = |path: &str| -> Vec<String> {
        reasons[path]
            .as_array()
            .unwrap()
            .iter()
            .map(|reason| {
                reason["source"]["pointer"]
                    .as_str()
                    .unwrap_or_default()
                    .to_string()
            })
            .collect()
    };
    assert_eq!(
        about(&format!("/v1/appStoreVersions/{version}")),
        ["/data/relationships/build"]
    );
    assert!(
        reasons
            .keys()
            .any(|path| path.starts_with("/v1/appStoreVersionLocalizations/"))
    );
    assert!(
        reasons
            .keys()
            .any(|path| path.starts_with("/v1/ageRatingDeclarations/"))
    );
    assert_eq!(
        reasons["/v1/appScreenshotSets/9"][0]["detail"],
        "You must upload screenshots for 6.9-inch iPhone displays."
    );
    assert_eq!(apple.version_state(&version), "PREPARE_FOR_SUBMISSION");
    // An empty draft can not be submitted either.
    let (status, empty) = caller
        .set(
            "reviewSubmissions",
            &submission,
            json!({ "submitted": true }),
        )
        .await;
    assert_eq!((status, code(&empty)), (409, "STATE_ERROR"));

    apple.clear_submission_blocks(&app);
    apple.set_age_rating_answer(&app, "gambling", Some(json!(false)));
    apple.fill_listing(&version);
    let build = ready_build(&apple, &app, "1.1", "2");
    caller
        .patch(
            &format!("/v1/appStoreVersions/{version}/relationships/build"),
            to("builds", &build),
        )
        .await;
    let (_, refused) = caller.post("/v1/reviewSubmissionItems", item.clone()).await;
    let reasons = refused["errors"][0]["meta"]["associatedErrors"]
        .as_object()
        .unwrap();
    assert_eq!(
        reasons.len(),
        1,
        "only export compliance is left: {refused}"
    );
    caller
        .set(
            "builds",
            &build,
            json!({ "usesNonExemptEncryption": false }),
        )
        .await;
    let (status, added) = caller.post("/v1/reviewSubmissionItems", item).await;
    assert_eq!(status, 201, "{added}");
    assert_eq!(apple.version_state(&version), "READY_FOR_REVIEW");
}

#[tokio::test]
async fn a_rejected_version_is_submitted_again_and_a_submission_can_be_taken_back() {
    let (apple, caller, app) = live_app().await;
    let version = ready_version(&apple, &caller, &app, "1.1", "2").await;
    let submission = submit(&caller, &app, &version).await;
    apple.review(
        &submission,
        Review::Reject {
            reasons: vec!["Guideline 2.1".to_string()],
        },
    );
    assert_eq!(apple.version_state(&version), "REJECTED");
    let (_, open) = caller
        .get(&format!("/v1/reviewSubmissions?filter[app]={app}&filter[platform]=IOS&filter[state]=READY_FOR_REVIEW,UNRESOLVED_ISSUES&limit=1"))
        .await;
    assert_eq!(open["data"][0]["id"], submission.as_str());
    assert_eq!(open["data"][0]["attributes"]["state"], "UNRESOLVED_ISSUES");
    let (_, items) = caller
        .get(&format!("/v1/reviewSubmissions/{submission}/items?fields[reviewSubmissionItems]=appStoreVersion,state&include=appStoreVersion&fields[appStoreVersions]=versionString&limit=50"))
        .await;
    assert_eq!(items["data"][0]["attributes"]["state"], "REJECTED");
    assert_eq!(
        items["data"][0]["relationships"]["appStoreVersion"]["data"]["id"],
        version.as_str()
    );
    assert_eq!(
        items["included"][0]["attributes"],
        json!({ "versionString": "1.1" })
    );

    // A rejected version can be edited and its submission sent again.
    let (status, _) = caller
        .set(
            "appStoreVersions",
            &version,
            json!({ "copyright": "2027 Example" }),
        )
        .await;
    assert_eq!(status, 200);
    let (status, _) = caller
        .set(
            "reviewSubmissions",
            &submission,
            json!({ "submitted": true }),
        )
        .await;
    assert_eq!(status, 200);
    assert_eq!(apple.version_state(&version), "WAITING_FOR_REVIEW");

    let (status, _) = caller
        .set(
            "reviewSubmissions",
            &submission,
            json!({ "canceled": true }),
        )
        .await;
    assert_eq!(status, 200);
    assert_eq!(apple.version_state(&version), "DEVELOPER_REJECTED");
    assert_eq!(
        apple.submissions(&app)[0]["attributes"]["state"],
        "COMPLETE"
    );
    let (status, again) = caller
        .set(
            "reviewSubmissions",
            &submission,
            json!({ "canceled": true }),
        )
        .await;
    assert_eq!((status, code(&again)), (409, "STATE_ERROR"));
    // The version is free for a new submission.
    submit(&caller, &app, &version).await;
}

#[tokio::test]
async fn a_scheduled_version_is_released_when_its_date_comes() {
    let (apple, caller, app) = live_app().await;
    let version = ready_version(&apple, &caller, &app, "1.1", "2").await;
    let (status, undated) = caller
        .set(
            "appStoreVersions",
            &version,
            json!({ "releaseType": "SCHEDULED" }),
        )
        .await;
    assert_eq!(
        (status, code(&undated)),
        (409, "ENTITY_ERROR.ATTRIBUTE.INVALID")
    );
    let at = (caller.now / 3600 + 30) * 3600;
    let date = chrono::DateTime::from_timestamp(at, 0)
        .unwrap()
        .to_rfc3339();
    let (status, answer) = caller
        .set(
            "appStoreVersions",
            &version,
            json!({ "releaseType": "SCHEDULED", "earliestReleaseDate": date }),
        )
        .await;
    assert_eq!(status, 200, "{answer}");
    let submission = submit(&caller, &app, &version).await;
    apple.review(&submission, Review::Approve);
    assert_eq!(apple.version_state(&version), "PENDING_APPLE_RELEASE");
    // Only a version that waits for the developer takes a release request.
    let request = entity(
        "appStoreVersionReleaseRequests",
        None,
        json!({}),
        json!({ "appStoreVersion": to("appStoreVersions", &version) }),
    );
    let (status, early) = caller
        .post("/v1/appStoreVersionReleaseRequests", request)
        .await;
    assert_eq!((status, code(&early)), (409, "STATE_ERROR"));
    apple
        .served
        .shared
        .clock
        .advance(Duration::from_secs(31 * 3600));
    assert_eq!(apple.version_state(&version), "READY_FOR_DISTRIBUTION");
}

#[tokio::test]
async fn apple_refuses_versions_and_builds_that_conflict() {
    let (apple, caller, app) = live_app().await;
    let new_version = |version: &str| {
        entity(
            "appStoreVersions",
            None,
            json!({ "platform": "IOS", "versionString": version }),
            json!({ "app": to("apps", &app) }),
        )
    };
    let (status, used) = caller
        .post("/v1/appStoreVersions", new_version("1.0"))
        .await;
    assert_eq!(
        (status, code(&used)),
        (409, "ENTITY_ERROR.ATTRIBUTE.INVALID.DUPLICATE")
    );
    assert_eq!(
        used["errors"][0]["source"]["pointer"],
        "/data/attributes/versionString"
    );
    let (status, lower) = caller
        .post("/v1/appStoreVersions", new_version("0.9"))
        .await;
    assert_eq!(
        (status, code(&lower)),
        (409, "ENTITY_ERROR.ATTRIBUTE.INVALID")
    );
    let (status, made) = caller
        .post("/v1/appStoreVersions", new_version("1.1"))
        .await;
    assert_eq!(status, 201);
    let version = made["data"]["id"].as_str().unwrap();
    // One version in progress at a time.
    let (status, second) = caller
        .post("/v1/appStoreVersions", new_version("1.2"))
        .await;
    assert_eq!(
        (status, code(&second)),
        (409, "ENTITY_ERROR.RELATIONSHIP.INVALID")
    );
    assert_eq!(
        detail(&second),
        "You cannot create a new version of the App in the current state."
    );
    // The editable version can take another version string instead.
    let (status, _) = caller
        .set(
            "appStoreVersions",
            version,
            json!({ "versionString": "1.2" }),
        )
        .await;
    assert_eq!(status, 200);

    let attach = |build: String| {
        let path = format!("/v1/appStoreVersions/{version}/relationships/build");
        let caller = &caller;
        async move { caller.patch(&path, to("builds", &build)).await }
    };
    let processing = apple.receive_build(&app, "1.2", "3");
    assert_eq!(
        attach(processing.clone()).await.0,
        409,
        "a build still processing"
    );
    let other_train = ready_build(&apple, &app, "1.3", "4");
    assert_eq!(
        attach(other_train).await.0,
        409,
        "a build of another version"
    );
    let live_build = apple.find_build(&app, "1.0", "1").unwrap();
    assert_eq!(
        attach(live_build).await.0,
        409,
        "the build of the live version"
    );
    apple.finish_processing(&processing, Processed::Valid);
    assert_eq!(attach(processing.clone()).await.0, 204);
    let (_, attached) = caller
        .get(&format!(
            "/v1/appStoreVersions/{version}/build?fields[builds]=version"
        ))
        .await;
    assert_eq!(attached["data"]["id"], processing.as_str());
    // Export compliance is answered once.
    assert_eq!(
        caller
            .set(
                "builds",
                &processing,
                json!({ "usesNonExemptEncryption": true })
            )
            .await
            .0,
        200
    );
    let (status, twice) = caller
        .set(
            "builds",
            &processing,
            json!({ "usesNonExemptEncryption": false }),
        )
        .await;
    assert_eq!(
        (status, detail(&twice)),
        (409, "You cannot update when the value is already set.")
    );
    // "What's New" has its length, and a second listing for a language is a duplicate.
    let listing = entity(
        "appStoreVersionLocalizations",
        None,
        json!({ "locale": "en-US", "whatsNew": "x".repeat(4001) }),
        json!({ "appStoreVersion": to("appStoreVersions", version) }),
    );
    let (status, long) = caller
        .post("/v1/appStoreVersionLocalizations", listing)
        .await;
    assert_eq!(
        (status, code(&long)),
        (409, "ENTITY_ERROR.ATTRIBUTE.INVALID")
    );
    let listing = entity(
        "appStoreVersionLocalizations",
        None,
        json!({ "locale": "en-US" }),
        json!({ "appStoreVersion": to("appStoreVersions", version) }),
    );
    let (status, twice) = caller
        .post("/v1/appStoreVersionLocalizations", listing)
        .await;
    assert_eq!(
        (status, code(&twice)),
        (409, "ENTITY_ERROR.ATTRIBUTE.INVALID.DUPLICATE")
    );
    // A second draft submission for the platform is refused.
    let draft = entity(
        "reviewSubmissions",
        None,
        json!({ "platform": "IOS" }),
        json!({ "app": to("apps", &app) }),
    );
    assert_eq!(
        caller.post("/v1/reviewSubmissions", draft.clone()).await.0,
        201
    );
    let (status, second) = caller.post("/v1/reviewSubmissions", draft).await;
    assert_eq!(status, 409);
    assert!(detail(&second).contains("still in progress"), "{second}");
}

#[tokio::test]
async fn the_first_version_of_an_app_takes_no_whats_new() {
    let apple = Apple::start().await;
    let caller = Caller::new(&apple, "MANAGER001", Role::AppManager);
    let app = apple.add_app("com.example.new", "New");
    let version = caller
        .create(
            "appStoreVersions",
            json!({ "platform": "IOS", "versionString": "1.0" }),
            json!({ "app": to("apps", &app) }),
        )
        .await;
    let (_, listing) = caller
        .get(&format!(
            "/v1/appStoreVersions/{version}/appStoreVersionLocalizations"
        ))
        .await;
    let localization = listing["data"][0]["id"].as_str().unwrap();
    let (status, refused) = caller
        .set(
            "appStoreVersionLocalizations",
            localization,
            json!({ "whatsNew": "First." }),
        )
        .await;
    assert_eq!((status, code(&refused)), (409, "STATE_ERROR"));
    assert_eq!(
        refused["errors"][0]["source"]["pointer"],
        "/data/attributes/whatsNew"
    );
    let (status, _) = caller
        .set(
            "appStoreVersionLocalizations",
            localization,
            json!({ "description": "New." }),
        )
        .await;
    assert_eq!(status, 200);
    // Nothing is attached yet: the stand-in answers as its knob says.
    let (status, none) = caller
        .get(&format!("/v1/appStoreVersions/{version}/build"))
        .await;
    assert_eq!((status, &none["data"]), (200, &Value::Null));
    apple.set_knobs(|knobs| knobs.missing_to_one_is_404 = true);
    let (status, none) = caller
        .get(&format!(
            "/v1/appStoreVersions/{version}/appStoreVersionPhasedRelease"
        ))
        .await;
    assert_eq!((status, code(&none)), (404, "NOT_FOUND"));
}

/// Reserving, sending in parts, committing and processing a screenshot, and
/// what Apple refuses on the way.
#[tokio::test]
async fn a_screenshot_is_sent_in_parts_and_holds_the_review_until_it_is_processed() {
    let (apple, caller, app) = live_app().await;
    let version = ready_version(&apple, &caller, &app, "1.1", "2").await;
    let (_, localizations) = caller
        .get(&format!(
            "/v1/appStoreVersions/{version}/appStoreVersionLocalizations"
        ))
        .await;
    let localization = localizations["data"][0]["id"].as_str().unwrap();
    let set = caller
        .create(
            "appScreenshotSets",
            json!({ "screenshotDisplayType": "APP_IPHONE_67" }),
            json!({ "appStoreVersionLocalization": to("appStoreVersionLocalizations", localization) }),
        )
        .await;
    let file = [7u8; 1500];
    let shot = caller
        .create(
            "appScreenshots",
            json!({ "fileName": "1.png", "fileSize": file.len() }),
            json!({ "appScreenshotSet": to("appScreenshotSets", &set) }),
        )
        .await;
    let checksum = |bytes: &[u8]| {
        use md5::Digest;
        json!({ "uploaded": true, "sourceFileChecksum": hex::encode(md5::Md5::digest(bytes)) })
    };

    let (early, _) = caller.set("appScreenshots", &shot, checksum(&file)).await;
    assert_eq!(early, 409, "no part has arrived");
    let (_, reserved) = caller.get(&format!("/v1/appScreenshots/{shot}")).await;
    let operations = reserved["data"]["attributes"]["uploadOperations"].clone();
    let operations = operations.as_array().unwrap();
    assert_eq!(operations.len(), 2);
    for part in operations {
        let from = part["offset"].as_u64().unwrap() as usize;
        let to = from + part["length"].as_u64().unwrap() as usize;
        let send = || {
            caller
                .http
                .put(part["url"].as_str().unwrap())
                .header("content-type", "image/png")
                .body(file[from..to].to_vec())
        };
        // The upload host is not the API and must not see its token.
        let told = send().bearer_auth("token").send().await.unwrap();
        assert_eq!(told.status(), 400);
        assert_eq!(send().send().await.unwrap().status(), 200);
    }
    let (status, answer) = caller
        .set("appScreenshots", &shot, checksum(b"other"))
        .await;
    assert_eq!(status, 200, "{answer}");
    let shown = || {
        let shots = apple.screenshots(&version, "en-US", "APP_IPHONE_67");
        shots[0].1.clone()
    };
    assert_eq!(shown(), "UPLOAD_COMPLETE");
    apple.served.shared.clock.advance(Duration::from_secs(5));
    let (_, failed) = caller.get(&format!("/v1/appScreenshots/{shot}")).await;
    let state = &failed["data"]["attributes"]["assetDeliveryState"];
    assert_eq!(state["state"], "FAILED", "{state}");

    let submission = caller
        .create(
            "reviewSubmissions",
            json!({ "platform": "IOS" }),
            json!({ "app": to("apps", &app) }),
        )
        .await;
    let item = entity(
        "reviewSubmissionItems",
        None,
        json!({}),
        json!({
            "reviewSubmission": to("reviewSubmissions", &submission),
            "appStoreVersion": to("appStoreVersions", &version),
        }),
    );
    let (status, answer) = caller.post("/v1/reviewSubmissionItems", item.clone()).await;
    assert_eq!(status, 409, "{answer}");
    let (gone, _) = caller.delete(&format!("/v1/appScreenshots/{shot}")).await;
    assert_eq!(gone, 204);
    let (status, answer) = caller.post("/v1/reviewSubmissionItems", item).await;
    assert_eq!(status, 201, "{answer}");
}

#[tokio::test]
async fn tokens_are_checked_as_apple_documents_them() {
    let (apple, caller, _) = live_app().await;
    let try_with = |token: Option<String>| {
        let caller = &caller;
        async move {
            let response = caller
                .send(Method::GET, "/v1/apps", token.as_deref(), None)
                .await;
            (
                response.status().as_u16(),
                response.json::<Value>().await.unwrap(),
            )
        }
    };
    let now = caller.now;
    assert_eq!(try_with(Some(caller.token_with(json!({})))).await.0, 200);
    let (status, refused) = try_with(None).await;
    assert_eq!((status, code(&refused)), (401, "NOT_AUTHORIZED"));
    assert_eq!(
        refused["errors"][0]["title"],
        "Authentication credentials are missing or invalid."
    );
    assert_eq!(refused["errors"][0]["status"], "401");
    for (why, claims) in [
        (
            "it lives longer than 20 minutes",
            json!({ "exp": now + 21 * 60 }),
        ),
        (
            "it has expired",
            json!({ "iat": now - 900, "exp": now - 1 }),
        ),
        (
            "the audience is wrong",
            json!({ "aud": "appstoreconnect-v2" }),
        ),
        (
            "the issuer is another team",
            json!({ "iss": "00000000-0000-0000-0000-000000000000" }),
        ),
        (
            "its scope is another request",
            json!({ "scope": ["GET /v1/builds"] }),
        ),
    ] {
        assert_eq!(
            try_with(Some(caller.token_with(claims))).await.0,
            401,
            "{why}"
        );
    }
    // A scope covers its request, whatever the paging parameters.
    let scoped =
        caller.token_with(json!({ "scope": ["GET /v1/apps?filter[bundleId]=com.example.app"] }));
    let path = "/v1/apps?limit=5&filter[bundleId]=com.example.app";
    assert_eq!(
        caller
            .send(Method::GET, path, Some(&scoped), None)
            .await
            .status(),
        200
    );
    assert_eq!(try_with(Some(scoped)).await.0, 401);
    // A token signed with another key, and one that names a key Apple never issued.
    let stranger = EncodingKey::from_rsa_pem(keys::GITHUB_APP_PRIVATE.as_bytes()).unwrap();
    let mut header = Header::new(Algorithm::RS256);
    header.kid = Some("MANAGER001".to_string());
    let claims =
        json!({ "iss": ISSUER, "iat": now, "exp": now + 600, "aud": "appstoreconnect-v1" });
    let forged = jsonwebtoken::encode(&header, &claims, &stranger).unwrap();
    assert_eq!(try_with(Some(forged)).await.0, 401);

    // A token good now is refused once its time is up, and for good once the key is revoked.
    let token = caller.token_with(json!({}));
    apple.served.shared.clock.advance(Duration::from_secs(601));
    assert_eq!(try_with(Some(token)).await.0, 401);
    let later = Caller {
        now: apple.served.shared.clock.now(),
        ..caller
    };
    assert_eq!(later.get("/v1/apps").await.0, 200);
    apple.revoke_key("MANAGER001");
    let (status, revoked) = later.get("/v1/apps").await;
    assert_eq!((status, code(&revoked)), (401, "NOT_AUTHORIZED"));
    let (exit, printed) = later.altool("upload", "com.example.app", "1.1", "2").await;
    assert_eq!(exit, "1", "{printed}");
}

#[tokio::test]
async fn a_key_does_only_what_its_role_allows() {
    let (apple, manager, app) = live_app().await;
    let developer = Caller::new(&apple, "DEVELOPER1", Role::Developer);
    let sales = Caller::new(&apple, "SALES00001", Role::Sales);
    let admin = Caller::new(&apple, "ADMIN00001", Role::Admin);
    apple.add_user("pat@example.com", &["ADMIN"]);

    let submission = entity(
        "reviewSubmissions",
        None,
        json!({ "platform": "IOS" }),
        json!({ "app": to("apps", &app) }),
    );
    let (status, refused) = developer
        .post("/v1/reviewSubmissions", submission.clone())
        .await;
    assert_eq!((status, code(&refused)), (403, "FORBIDDEN_ERROR"));
    let device = entity(
        "devices",
        None,
        json!({ "name": "Phone", "udid": "00008030-001A2B3C4D5E6F70", "platform": "IOS" }),
        json!({}),
    );
    assert_eq!(developer.post("/v1/devices", device.clone()).await.0, 403);
    assert_eq!(developer.get("/v1/devices").await.0, 200);
    assert_eq!(developer.get("/v1/users").await.0, 403);
    // A Developer uploads builds and runs TestFlight.
    let build = ready_build(&apple, &app, "1.1", "2");
    assert_eq!(
        developer
            .set(
                "builds",
                &build,
                json!({ "usesNonExemptEncryption": false })
            )
            .await
            .0,
        200
    );
    assert_eq!(
        developer
            .altool("upload", "com.example.app", "1.1", "3")
            .await
            .0,
        "0"
    );

    assert_eq!(
        manager.post("/v1/reviewSubmissions", submission).await.0,
        201
    );
    assert_eq!(manager.post("/v1/devices", device).await.0, 201);
    assert_eq!(manager.get("/v1/users").await.0, 403);
    let (status, users) = admin.get("/v1/users?filter[roles]=ADMIN").await;
    assert_eq!(
        (status, users["data"][0]["attributes"]["username"].as_str()),
        (200, Some("pat@example.com"))
    );
    assert_eq!(sales.get("/v1/apps").await.0, 403);
    assert_eq!(
        sales
            .altool("upload", "com.example.app", "1.1", "4")
            .await
            .0,
        "1"
    );
}

#[tokio::test]
async fn requests_are_checked_against_apples_own_list_of_parameters() {
    let (_apple, caller, app) = live_app().await;
    let problem = |answer: (u16, Value)| {
        let error = &answer.1["errors"][0];
        (
            answer.0,
            error["code"].as_str().unwrap_or_default().to_string(),
            error["source"]["parameter"]
                .as_str()
                .unwrap_or_default()
                .to_string(),
        )
    };
    let is = |status: u16, code: &str, parameter: &str| {
        (status, code.to_string(), parameter.to_string())
    };
    // Apple's own example of a misspelled filter.
    let misspelled = caller.get("/v1/betaTesters?filter[emaill]=kate").await;
    assert_eq!(detail(&misspelled.1), "'emaill' is not a valid filter type");
    assert_eq!(
        problem(misspelled),
        is(400, "PARAMETER_ERROR.INVALID", "filter[emaill]")
    );
    assert_eq!(
        problem(caller.get("/v1/apps?foo=1").await),
        is(400, "PARAMETER_ERROR.ILLEGAL", "foo")
    );
    assert_eq!(
        problem(caller.get("/v1/apps?limit=201").await),
        is(400, "PARAMETER_ERROR.INVALID", "limit")
    );
    assert_eq!(
        problem(
            caller
                .get(&format!(
                    "/v1/apps/{app}/appStoreVersions?filter[platform]=IPHONE"
                ))
                .await
        ),
        is(400, "PARAMETER_ERROR.INVALID", "filter[platform]")
    );
    assert_eq!(
        problem(
            caller
                .get("/v1/builds?fields[builds]=version,buildNumber")
                .await
        ),
        is(400, "PARAMETER_ERROR.INVALID", "fields[builds]")
    );
    assert_eq!(
        problem(caller.get("/v1/builds?sort=-createdDate").await),
        is(400, "PARAMETER_ERROR.INVALID", "sort")
    );
    assert_eq!(
        problem(
            caller
                .get("/v1/reviewSubmissions?filter[platform]=IOS")
                .await
        ),
        is(400, "PARAMETER_ERROR.REQUIRED", "filter[app]")
    );
    assert_eq!(
        problem(caller.get("/v1/bananas").await),
        is(404, "PATH_ERROR", "")
    );
    assert_eq!(
        problem(caller.get("/v1/apps/9999999999").await),
        is(404, "NOT_FOUND", "")
    );
    assert_eq!(
        problem(caller.patch("/v1/apps", json!({})).await),
        is(405, "METHOD_NOT_ALLOWED", "")
    );
    // A real path the stand-in has no handler for says so, in no Apple code.
    assert_eq!(
        problem(caller.get("/v1/customerReviews/1").await),
        is(501, "STAND_IN.NOT_COVERED", "")
    );

    // Entities: not JSON, the wrong shape, then unacceptable data.
    let token = caller.token_with(json!({}));
    let raw = |body: &'static str, kind: &'static str| {
        let request = caller
            .http
            .post(format!("{}/v1/appStoreVersions", caller.url))
            .bearer_auth(&token)
            .header("content-type", kind)
            .body(body);
        async move {
            let response = request.send().await.unwrap();
            (
                response.status().as_u16(),
                response.json::<Value>().await.unwrap(),
            )
        }
    };
    assert_eq!(raw("{}", "text/plain").await.0, 415);
    let (status, answer) = raw("{", "application/json").await;
    assert_eq!((status, code(&answer)), (400, "ENTITY_INVALID"));
    let (status, answer) = raw(r#"{"dta":{}}"#, "application/json").await;
    assert_eq!((status, code(&answer)), (422, "ENTITY_UNPROCESSABLE"));
    let version = |attributes: Value, relationships: Value| {
        caller.post(
            "/v1/appStoreVersions",
            entity("appStoreVersions", None, attributes, relationships),
        )
    };
    let app_link = json!({ "app": to("apps", &app) });
    let (status, answer) = version(
        json!({ "platform": "IPADOS", "versionString": "2.0" }),
        app_link.clone(),
    )
    .await;
    assert_eq!(
        (status, code(&answer)),
        (409, "ENTITY_ERROR.ATTRIBUTE.TYPE")
    );
    assert_eq!(
        answer["errors"][0]["source"]["pointer"],
        "/data/attributes/platform"
    );
    let (status, answer) = version(json!({ "platform": "IOS" }), app_link.clone()).await;
    assert_eq!(
        (status, code(&answer)),
        (409, "ENTITY_ERROR.ATTRIBUTE.REQUIRED")
    );
    let (status, answer) = version(
        json!({ "platform": "IOS", "versionString": "2.0", "build": "7" }),
        app_link,
    )
    .await;
    assert_eq!(
        (status, code(&answer)),
        (409, "ENTITY_ERROR.ATTRIBUTE.UNKNOWN")
    );
    let (status, answer) = version(
        json!({ "platform": "IOS", "versionString": "2.0" }),
        json!({}),
    )
    .await;
    assert_eq!(
        (status, code(&answer)),
        (409, "ENTITY_ERROR.RELATIONSHIP.REQUIRED")
    );
    let (status, answer) = version(
        json!({ "platform": "IOS", "versionString": "2.0" }),
        json!({ "app": to("apps", "1") }),
    )
    .await;
    assert_eq!(
        (status, code(&answer)),
        (409, "ENTITY_ERROR.RELATIONSHIP.INVALID")
    );
}

#[tokio::test]
async fn lists_are_paged_filtered_and_shaped_as_json_api() {
    let (apple, caller, app) = live_app().await;
    for number in 0..5 {
        apple.add_device(
            &format!("Phone {number}"),
            &format!("00008030-00000000000000{number:02}"),
        );
    }
    let mut names = Vec::new();
    let mut next = "/v1/devices?limit=2&fields[devices]=name&sort=-name".to_string();
    let mut pages = 0;
    loop {
        let (status, page) = caller.get(&next).await;
        assert_eq!(status, 200, "{page}");
        assert_eq!(page["meta"]["paging"]["total"], 5);
        assert_eq!(page["meta"]["paging"]["limit"], 2);
        for device in page["data"].as_array().unwrap() {
            assert_eq!(device["type"], "devices");
            assert_eq!(
                device["attributes"].as_object().unwrap().len(),
                1,
                "only the field asked for"
            );
            assert!(
                device["links"]["self"]
                    .as_str()
                    .unwrap()
                    .starts_with(&caller.url)
            );
            names.push(device["attributes"]["name"].as_str().unwrap().to_string());
        }
        pages += 1;
        match page["links"]["next"].as_str() {
            Some(link) => {
                assert!(link.starts_with(&format!("{}/v1/devices?", caller.url)));
                next = link.to_string();
            }
            None => break,
        }
    }
    assert_eq!(pages, 3);
    assert_eq!(
        names,
        ["Phone 4", "Phone 3", "Phone 2", "Phone 1", "Phone 0"]
    );
    assert_eq!(caller.get("/v1/devices?cursor=nonsense").await.0, 400);

    // A bundle ID filter matches from the start, so a caller has to compare.
    apple.add_app("com.example.app.widget", "Widget");
    let (_, apps) = caller
        .get("/v1/apps?filter[bundleId]=com.example.app&fields[apps]=bundleId&limit=5")
        .await;
    assert_eq!(apps["data"].as_array().unwrap().len(), 2);

    // An included relationship carries its linkage and the resource itself.
    let version = ready_version(&apple, &caller, &app, "1.1", "2").await;
    let (_, versions) = caller
        .get(&format!(
            "/v1/apps/{app}/appStoreVersions?filter[platform]=IOS&fields[appStoreVersions]=versionString,appVersionState,build&include=build&fields[builds]=version&limit=10"
        ))
        .await;
    let newest = &versions["data"][0];
    assert_eq!(newest["id"], version.as_str());
    assert_eq!(
        newest["attributes"],
        json!({ "versionString": "1.1", "appVersionState": "PREPARE_FOR_SUBMISSION" })
    );
    let build = newest["relationships"]["build"]["data"]["id"]
        .as_str()
        .unwrap();
    let included = versions["included"].as_array().unwrap();
    let shipped = included
        .iter()
        .find(|build_seen| build_seen["id"] == build)
        .unwrap();
    assert_eq!(
        (shipped["type"].as_str(), &shipped["attributes"]),
        (Some("builds"), &json!({ "version": "2" }))
    );
    // Without `include`, a relationship is a pair of links.
    let (_, plain) = caller.get(&format!("/v1/appStoreVersions/{version}")).await;
    let relationship = &plain["data"]["relationships"]["build"];
    assert!(
        relationship["data"].is_null() && relationship["links"]["related"].is_string(),
        "{relationship}"
    );
    let (_, editable) = caller
        .get(&format!("/v1/apps/{app}/appStoreVersions?filter[appVersionState]=PREPARE_FOR_SUBMISSION,REJECTED&filter[platform]=IOS"))
        .await;
    assert_eq!(editable["data"].as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn the_hourly_limit_answers_429_until_the_hour_rolls_on() {
    let (apple, caller, _) = live_app().await;
    apple.set_hourly_limit(2);
    let token = caller.token_with(json!({}));
    let ask = || async {
        let response = caller
            .send(Method::GET, "/v1/apps", Some(&token), None)
            .await;
        let rate = response.headers()["x-rate-limit"]
            .to_str()
            .unwrap()
            .to_string();
        (
            response.status().as_u16(),
            rate,
            response.json::<Value>().await.unwrap(),
        )
    };
    assert_eq!(ask().await.1, "user-hour-lim:2;user-hour-rem:1;");
    assert_eq!(ask().await.1, "user-hour-lim:2;user-hour-rem:0;");
    let (status, rate, refused) = ask().await;
    assert_eq!((status, code(&refused)), (429, "RATE_LIMIT_EXCEEDED"));
    assert_eq!(rate, "user-hour-lim:2;user-hour-rem:0;");
    apple.served.shared.clock.advance(Duration::from_secs(3601));
    let later = Caller {
        now: apple.served.shared.clock.now(),
        ..caller
    };
    assert_eq!(later.get("/v1/apps").await.0, 200);
}

#[tokio::test]
async fn testflight_holds_a_build_back_until_it_is_processed_cleared_and_reviewed() {
    let (apple, caller, app) = live_app().await;
    let internal = apple.add_beta_group(&app, "Team", true, true);
    let external = apple.add_beta_group(&app, "Friends", false, false);
    apple.add_tester("kate@example.com", &[&external]);
    let build = apple.receive_build(&app, "1.1", "2");
    let states = || async {
        let (_, detail) = caller
            .get(&format!("/v1/builds/{build}/buildBetaDetail?fields[buildBetaDetails]=internalBuildState,externalBuildState"))
            .await;
        let attributes = &detail["data"]["attributes"];
        (
            attributes["internalBuildState"]
                .as_str()
                .unwrap()
                .to_string(),
            attributes["externalBuildState"]
                .as_str()
                .unwrap()
                .to_string(),
        )
    };
    let both = |state: &str| (state.to_string(), state.to_string());
    let groups = |ids: &[&str]| json!({ "data": ids.iter().map(|id| json!({ "type": "betaGroups", "id": id })).collect::<Vec<_>>() });
    let add_to = format!("/v1/builds/{build}/relationships/betaGroups");
    let beta_review = entity(
        "betaAppReviewSubmissions",
        None,
        json!({}),
        json!({ "build": to("builds", &build) }),
    );

    assert_eq!(states().await, both("PROCESSING"));
    assert_eq!(
        caller.post(&add_to, groups(&[&external])).await.0,
        409,
        "a build still processing"
    );
    apple.finish_processing(&build, Processed::Valid);
    assert_eq!(states().await, both("MISSING_EXPORT_COMPLIANCE"));
    assert_eq!(
        caller
            .post("/v1/betaAppReviewSubmissions", beta_review.clone())
            .await
            .0,
        409
    );
    caller
        .set(
            "builds",
            &build,
            json!({ "usesNonExemptEncryption": false }),
        )
        .await;
    assert_eq!(
        states().await,
        (
            "IN_BETA_TESTING".to_string(),
            "READY_FOR_BETA_SUBMISSION".to_string()
        )
    );

    // A group that gets every build takes none by hand.
    let (status, refused) = caller.post(&add_to, groups(&[&internal])).await;
    assert_eq!(
        (status, detail(&refused)),
        (409, "Cannot add internal group to a build.")
    );
    assert_eq!(caller.post(&add_to, groups(&[&external])).await.0, 204);
    let notes = caller
        .create(
            "betaBuildLocalizations",
            json!({ "locale": "en-US", "whatsNew": "Try the new list." }),
            json!({ "build": to("builds", &build) }),
        )
        .await;
    let (_, listed) = caller.get(&format!("/v1/builds/{build}/betaBuildLocalizations?fields[betaBuildLocalizations]=locale&limit=50")).await;
    assert_eq!(listed["data"][0]["id"], notes.as_str());
    assert_eq!(
        caller
            .post("/v1/betaAppReviewSubmissions", beta_review.clone())
            .await
            .0,
        201
    );
    assert_eq!(states().await.1, "WAITING_FOR_BETA_REVIEW");
    assert_eq!(
        caller
            .post("/v1/betaAppReviewSubmissions", beta_review)
            .await
            .0,
        409,
        "submitted twice"
    );
    apple.beta_review(&build, BetaReview::Approve);
    assert_eq!(states().await.1, "IN_BETA_TESTING");

    let (_, groups_seen) = caller
        .get(&format!("/v1/betaGroups?filter[app]={app}&fields[betaGroups]=name,isInternalGroup,hasAccessToAllBuilds&limit=200"))
        .await;
    assert_eq!(groups_seen["data"].as_array().unwrap().len(), 2);
    apple.set_beta_usage(
        &build,
        BetaUsage {
            installs: 4,
            sessions: 9,
            crashes: 1,
            ..BetaUsage::default()
        },
    );
    let (_, usage) = caller
        .get(&format!("/v1/builds/{build}/metrics/betaBuildUsages"))
        .await;
    assert_eq!(
        usage["data"][0]["dataPoints"][0]["values"]["installCount"],
        4
    );

    // After 90 days the build is expired and of no more use.
    apple
        .served
        .shared
        .clock
        .advance(Duration::from_secs(91 * 24 * 3600));
    let later = Caller {
        now: apple.served.shared.clock.now(),
        ..caller
    };
    let (_, seen) = later
        .get(&format!("/v1/builds/{build}?fields[builds]=expired"))
        .await;
    assert_eq!(seen["data"]["attributes"]["expired"], true);
    let (_, detail) = later
        .get(&format!("/v1/builds/{build}/buildBetaDetail"))
        .await;
    assert_eq!(
        detail["data"]["attributes"]["externalBuildState"],
        "EXPIRED"
    );
}

#[tokio::test]
async fn signing_assets_follow_apples_limits() {
    let (apple, caller, _) = live_app().await;
    let (_, bundles) = caller
        .get("/v1/bundleIds?limit=200&fields[bundleIds]=identifier,name,platform&filter[platform]=IOS&filter[identifier]=com.example.app")
        .await;
    let bundle = bundles["data"][0]["id"].as_str().unwrap().to_string();
    let certificate = |kind: &str| {
        entity(
            "certificates",
            None,
            json!({ "certificateType": kind, "csrContent": "-----BEGIN CERTIFICATE REQUEST-----\nMIIB\n-----END CERTIFICATE REQUEST-----" }),
            json!({}),
        )
    };
    apple.set_knobs(|knobs| knobs.certificate_limit = 1);
    let (status, made) = caller
        .post("/v1/certificates", certificate("DISTRIBUTION"))
        .await;
    assert_eq!(status, 201);
    let distribution = made["data"]["id"].as_str().unwrap().to_string();
    assert!(made["data"]["attributes"]["certificateContent"].is_string());
    let (status, full) = caller
        .post("/v1/certificates", certificate("DISTRIBUTION"))
        .await;
    assert_eq!(status, 409);
    assert!(
        detail(&full).contains("already have a current Distribution certificate"),
        "{full}"
    );
    let (_, listed) = caller
        .get("/v1/certificates?limit=200&filter[certificateType]=DISTRIBUTION,IOS_DISTRIBUTION&fields[certificates]=certificateType,serialNumber,expirationDate,certificateContent,activated")
        .await;
    assert_eq!(listed["data"].as_array().unwrap().len(), 1);

    let device = |udid: &str| {
        entity(
            "devices",
            None,
            json!({ "name": "Phone", "udid": udid, "platform": "IOS" }),
            json!({}),
        )
    };
    let (status, made) = caller
        .post("/v1/devices", device("00008030-001A2B3C4D5E6F70"))
        .await;
    assert_eq!(status, 201);
    let phone = made["data"]["id"].as_str().unwrap().to_string();
    let (status, twice) = caller
        .post("/v1/devices", device("00008030-001a2b3c4d5e6f70"))
        .await;
    assert_eq!(status, 409);
    assert!(
        detail(&twice).contains("already exists on this team"),
        "{twice}"
    );
    assert_eq!(
        caller.post("/v1/devices", device("not-a-udid")).await.0,
        409
    );

    let profile = |name: &str, kind: &str, devices: &[&str]| {
        let mut relationships = json!({
            "bundleId": to("bundleIds", &bundle),
            "certificates": { "data": [{ "type": "certificates", "id": distribution }] },
        });
        if !devices.is_empty() {
            relationships["devices"] = json!({ "data": devices.iter().map(|id| json!({ "type": "devices", "id": id })).collect::<Vec<_>>() });
        }
        entity(
            "profiles",
            None,
            json!({ "name": name, "profileType": kind }),
            relationships,
        )
    };
    assert_eq!(
        caller
            .post("/v1/profiles", profile("Ad hoc", "IOS_APP_ADHOC", &[]))
            .await
            .0,
        409,
        "ad hoc without devices"
    );
    let (status, made) = caller
        .post(
            "/v1/profiles",
            profile("Ad hoc", "IOS_APP_ADHOC", &[&phone]),
        )
        .await;
    assert_eq!(status, 201, "{made}");
    let ad_hoc = made["data"]["id"].as_str().unwrap().to_string();
    assert_eq!(made["data"]["attributes"]["profileState"], "ACTIVE");
    assert_eq!(
        caller
            .post("/v1/profiles", profile("Store", "IOS_APP_STORE", &[]))
            .await
            .0,
        201
    );
    let (status, named) = caller
        .post("/v1/profiles", profile("Store", "IOS_APP_STORE", &[]))
        .await;
    assert_eq!(status, 409);
    assert!(
        detail(&named).contains("Multiple profiles found with the name 'Store'"),
        "{named}"
    );
    assert_eq!(
        caller
            .post(
                "/v1/profiles",
                profile("Dev", "IOS_APP_DEVELOPMENT", &[&phone])
            )
            .await
            .0,
        409,
        "a distribution certificate"
    );

    // Revoking the certificate frees its place and breaks its profiles.
    assert_eq!(
        caller
            .delete(&format!("/v1/certificates/{distribution}"))
            .await
            .0,
        204
    );
    let (_, broken) = caller
        .get(&format!("/v1/profiles/{ad_hoc}?include=certificates"))
        .await;
    assert_eq!(broken["data"]["attributes"]["profileState"], "INVALID");
    assert_eq!(
        caller
            .post("/v1/certificates", certificate("DISTRIBUTION"))
            .await
            .0,
        201
    );
    assert_eq!(
        caller
            .delete(&format!("/v1/certificates/{distribution}"))
            .await
            .0,
        404
    );
}

#[tokio::test]
async fn altool_refuses_what_app_store_connect_refuses() {
    let (apple, caller, app) = live_app().await;
    let reason = |printed: &Value| {
        printed["product-errors"][0]["userInfo"]["NSLocalizedFailureReason"]
            .as_str()
            .unwrap_or_default()
            .to_string()
    };
    let (exit, printed) = caller.altool("upload", "com.example.app", "1.0", "2").await;
    assert_eq!(exit, "1");
    assert!(
        reason(&printed).contains("The train version '1.0' is closed for new build submissions"),
        "{printed}"
    );
    let (_, printed) = caller.altool("upload", "com.example.app", "0.9", "1").await;
    assert!(
        reason(&printed).contains(
            "must contain a higher version than that of the previously approved version [1.0]"
        ),
        "{printed}"
    );
    let (_, printed) = caller
        .altool("upload", "com.example.other", "1.1", "1")
        .await;
    assert!(
        reason(&printed).contains("No suitable application records were found"),
        "{printed}"
    );

    // Validating keeps nothing; uploading does.
    assert_eq!(
        caller
            .altool("validate", "com.example.app", "1.1", "5")
            .await
            .0,
        "0"
    );
    assert_eq!(apple.find_build(&app, "1.1", "5"), None);
    assert_eq!(
        caller
            .altool("upload", "com.example.app", "1.1", "5")
            .await
            .0,
        "0"
    );
    assert!(apple.find_build(&app, "1.1", "5").is_some());
    for number in ["5", "4"] {
        let (exit, printed) = caller
            .altool("upload", "com.example.app", "1.1", number)
            .await;
        assert_eq!(exit, "1");
        assert!(
            reason(&printed)
                .contains("The bundle version must be higher than the previously uploaded version"),
            "{printed}"
        );
    }
    // Another version train counts its build numbers on its own.
    assert_eq!(
        caller
            .altool("upload", "com.example.app", "1.2", "1")
            .await
            .0,
        "0"
    );
    // Apple lists a build some time after the upload; until then a lookup finds nothing.
    let build = apple.find_build(&app, "1.2", "1").unwrap();
    apple.set_build_listed(&build, false);
    let lookup = format!(
        "/v1/builds?filter[app]={app}&filter[preReleaseVersion.version]=1.2&sort=-uploadedDate&limit=200"
    );
    assert_eq!(caller.get(&lookup).await.1["data"], json!([]));
    apple.set_build_listed(&build, true);
    assert_eq!(caller.get(&lookup).await.1["data"][0]["id"], build.as_str());
}

#[tokio::test]
async fn what_a_release_reads_before_submitting_is_served() {
    let (apple, caller, app) = live_app().await;
    let version = apple.find_version(&app, "1.0").unwrap();
    let (_, infos) = caller
        .get(&format!(
            "/v1/apps/{app}/appInfos?fields[appInfos]=state,appStoreState&limit=5"
        ))
        .await;
    assert_eq!(
        infos["data"][0]["attributes"],
        json!({ "state": "READY_FOR_DISTRIBUTION", "appStoreState": "READY_FOR_SALE" })
    );
    let info = infos["data"][0]["id"].as_str().unwrap();
    apple.set_age_rating_answer(&app, "gambling", None);
    let (_, rating) = caller
        .get(&format!("/v1/appInfos/{info}/ageRatingDeclaration"))
        .await;
    assert_eq!(rating["data"]["type"], "ageRatingDeclarations");
    assert_eq!(rating["data"]["attributes"]["gambling"], Value::Null);
    assert_eq!(rating["data"]["attributes"]["violenceRealistic"], "NONE");
    let (_, contact) = caller
        .get(&format!(
            "/v1/appStoreVersions/{version}/appStoreReviewDetail"
        ))
        .await;
    assert_eq!(
        contact["data"]["attributes"]["contactEmail"],
        "review@example.com"
    );
    let (_, trains) = caller
        .get(&format!(
            "/v1/preReleaseVersions?filter[app]={app}&filter[version]=1.0&include=builds"
        ))
        .await;
    assert_eq!(trains["data"][0]["attributes"]["platform"], "IOS");
    assert_eq!(trains["included"][0]["attributes"]["version"], "1");

    // Metrics come in Apple's own media type and no other.
    apple.set_perf_power_metrics(
        &app,
        json!({ "version": "1.0", "productData": [{ "platform": "iOS", "metricCategories": [
            { "identifier": "HANG", "metrics": [] },
            { "identifier": "MEMORY", "metrics": [] },
        ]}]}),
    );
    let token = caller.token_with(json!({}));
    let metrics = |accept: &'static str| {
        let request = caller
            .http
            .get(format!(
                "{}/v1/apps/{app}/perfPowerMetrics?filter[metricType]=HANG,LAUNCH&filter[platform]=IOS",
                caller.url
            ))
            .bearer_auth(&token)
            .header("accept", accept);
        async move { request.send().await.unwrap() }
    };
    assert_eq!(metrics("application/json").await.status(), 406);
    let response = metrics("application/vnd.apple.xcode-metrics+json").await;
    assert_eq!(
        response.headers()["content-type"],
        "application/vnd.apple.xcode-metrics+json"
    );
    let document: Value = response.json().await.unwrap();
    let categories = document["productData"][0]["metricCategories"]
        .as_array()
        .unwrap();
    assert_eq!(categories.len(), 1);
    assert_eq!(categories[0]["identifier"], "HANG");
}

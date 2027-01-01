//! The Google Play stand-in, driven over HTTP as the Android Publisher and
//! Play Developer Reporting references describe.
#![cfg(feature = "play")]

use std::time::Duration;

use oore_fakes::google::Google;
use oore_fakes::google::play::{self, PUBLISHER_SCOPE, Release, Status, tiny_bundle};
use oore_fakes::google::reporting::{Issue, IssueKind, MetricSet, REPORTING_SCOPE};
use reqwest::{Client, Method, StatusCode};
use serde_json::{Value, json};

const APP: &str = "com.example.app";
const ROBOT: &str = "robot@stand-in.iam.gserviceaccount.com";

/// A stand-in and one service account's access to it.
struct Desk {
    google: Google,
    http: Client,
    token: String,
}

/// An access token for `email`, got as the OAuth guide says: a signed JWT
/// traded at the token endpoint.
async fn token(google: &Google, email: &str, scope: &str) -> String {
    let key: Value = serde_json::from_str(&google.service_account(email)).unwrap();
    let now = chrono::Utc::now().timestamp();
    let claims = json!({
        "iss": email,
        "scope": scope,
        "aud": key["token_uri"],
        "iat": now,
        "exp": now + 3600,
    });
    let signing_key =
        jsonwebtoken::EncodingKey::from_rsa_pem(key["private_key"].as_str().unwrap().as_bytes())
            .unwrap();
    let assertion = jsonwebtoken::encode(
        &jsonwebtoken::Header::new(jsonwebtoken::Algorithm::RS256),
        &claims,
        &signing_key,
    )
    .unwrap();
    let answer: Value = Client::new()
        .post(key["token_uri"].as_str().unwrap())
        .form(&[
            ("grant_type", "urn:ietf:params:oauth:grant-type:jwt-bearer"),
            ("assertion", &assertion),
        ])
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    answer["access_token"].as_str().unwrap().to_string()
}

impl Desk {
    /// A stand-in with [`APP`] and [`ROBOT`] invited to release it.
    async fn publishing() -> Self {
        let google = Google::start().await;
        google.play.add_app(APP);
        google.play.grant(ROBOT, APP);
        let token = token(&google, ROBOT, PUBLISHER_SCOPE).await;
        Self {
            google,
            http: Client::new(),
            token,
        }
    }

    /// A stand-in with [`ROBOT`] allowed to view the vitals of [`APP`].
    async fn reporting() -> Self {
        let google = Google::start().await;
        google.reporting.grant(ROBOT, APP);
        let token = token(&google, ROBOT, REPORTING_SCOPE).await;
        Self {
            google,
            http: Client::new(),
            token,
        }
    }

    async fn send(&self, method: Method, path: &str, body: Option<Value>) -> (StatusCode, Value) {
        let mut request = self
            .http
            .request(method, format!("{}{path}", self.google.served.url))
            .bearer_auth(&self.token);
        if let Some(body) = body {
            request = request.json(&body);
        }
        let response = request.send().await.unwrap();
        let status = response.status();
        let text = response.text().await.unwrap();
        (status, serde_json::from_str(&text).unwrap_or(Value::Null))
    }

    async fn edits(&self, method: Method, path: &str, body: Option<Value>) -> (StatusCode, Value) {
        let path = format!("/androidpublisher/v3/applications/{APP}/edits{path}");
        self.send(method, &path, body).await
    }

    async fn open_edit(&self) -> String {
        let (status, edit) = self.edits(Method::POST, "", None).await;
        assert_eq!(status, 200, "{edit}");
        edit["id"].as_str().unwrap().to_string()
    }

    async fn upload(&self, edit: &str, path: &str, bytes: Vec<u8>) -> (StatusCode, Value) {
        let response = self
            .http
            .post(format!(
                "{}/upload/androidpublisher/v3/applications/{APP}/edits/{edit}{path}?uploadType=media",
                self.google.served.url
            ))
            .bearer_auth(&self.token)
            .header("content-type", "application/octet-stream")
            .body(bytes)
            .send()
            .await
            .unwrap();
        let status = response.status();
        (status, response.json().await.unwrap_or(Value::Null))
    }

    /// Uploads a bundle with `version_code` and puts `release` on `track`.
    async fn stage(&self, edit: &str, track: &str, version_code: i64, release: Value) {
        let (status, body) = self
            .upload(edit, "/bundles", tiny_bundle(APP, version_code))
            .await;
        assert_eq!(status, 200, "{body}");
        self.put_track(edit, track, release).await;
    }

    async fn put_track(&self, edit: &str, track: &str, release: Value) {
        let (status, body) = self
            .edits(
                Method::PUT,
                &format!("/{edit}/tracks/{track}"),
                Some(json!({ "track": track, "releases": [release] })),
            )
            .await;
        assert_eq!(status, 200, "{body}");
    }

    async fn commit(&self, edit: &str) -> (StatusCode, Value) {
        self.edits(Method::POST, &format!("/{edit}:commit"), None)
            .await
    }

    /// Opens an edit, puts `release` on `track` and commits.
    async fn change_track(&self, track: &str, release: Value) -> (StatusCode, Value) {
        let edit = self.open_edit().await;
        self.put_track(&edit, track, release).await;
        self.commit(&edit).await
    }

    async fn reporting_query(&self, set: &str, body: Value) -> (StatusCode, Value) {
        let path = format!("/v1beta1/apps/{APP}/{set}:query");
        self.send(Method::POST, &path, Some(body)).await
    }
}

fn message(body: &Value) -> &str {
    body["error"]["message"].as_str().unwrap_or_default()
}

fn pacific(year: i32, month: u32, day: u32) -> Value {
    json!({ "year": year, "month": month, "day": day, "timeZone": { "id": "America/Los_Angeles" } })
}

#[tokio::test]
async fn an_edit_changes_nothing_until_its_commit_and_the_commit_ends_other_edits() {
    let desk = Desk::publishing().await;
    let other = "other@stand-in.iam.gserviceaccount.com";
    desk.google.play.grant(other, APP);
    let others = Desk {
        google: desk.google.clone(),
        http: Client::new(),
        token: token(&desk.google, other, PUBLISHER_SCOPE).await,
    };
    let rival = others.open_edit().await;

    let (status, edit) = desk.edits(Method::POST, "", Some(json!({}))).await;
    assert_eq!(status, 200);
    // int64 fields are strings.
    assert!(
        edit["expiryTimeSeconds"]
            .as_str()
            .unwrap()
            .parse::<i64>()
            .is_ok()
    );
    let edit = edit["id"].as_str().unwrap().to_string();

    let (status, bundle) = desk.upload(&edit, "/bundles", tiny_bundle(APP, 7)).await;
    assert_eq!(status, 200, "{bundle}");
    // A bundle's version code is an int32, so a number.
    assert_eq!(bundle["versionCode"], json!(7));
    assert_eq!(bundle["sha256"].as_str().unwrap().len(), 64);
    let (status, mapping) = desk
        .upload(
            &edit,
            "/apks/7/deobfuscationFiles/proguard",
            b"a -> b:".to_vec(),
        )
        .await;
    assert_eq!(status, 200);
    assert_eq!(
        mapping,
        json!({ "deobfuscationFile": { "symbolType": "proguard" } })
    );
    let (status, _) = desk
        .edits(
            Method::PATCH,
            &format!("/{edit}/listings/en-US"),
            Some(json!({ "title": "Example" })),
        )
        .await;
    assert_eq!(status, 200);
    let release = json!({
        "versionCodes": ["7"],
        "status": "inProgress",
        "userFraction": 0.2,
        "releaseNotes": [{ "language": "en-US", "text": "Faster." }],
        "inAppUpdatePriority": 3,
    });
    desk.put_track(&edit, "production", release).await;
    let (status, _) = desk
        .edits(Method::POST, &format!("/{edit}:validate"), None)
        .await;
    assert_eq!(status, 200);

    // Neither the app nor another edit sees any of it yet.
    assert!(desk.google.play.track(APP, "production").is_empty());
    assert!(desk.google.play.bundles(APP).is_empty());
    let (_, seen) = others
        .edits(Method::GET, &format!("/{rival}/tracks/production"), None)
        .await;
    assert_eq!(seen, json!({ "track": "production" }));

    let (status, committed) = desk.commit(&edit).await;
    assert_eq!(status, 200, "{committed}");
    assert_eq!(committed["id"], json!(edit));
    let live = desk.google.play.track(APP, "production");
    assert_eq!(live.len(), 1);
    assert_eq!(live[0].status, Status::InProgress);
    assert_eq!(live[0].user_fraction, Some(0.2));
    // A release without a name gets one from the bundle's version name.
    assert_eq!(live[0].name.as_deref(), Some("7 (1.0.7)"));
    assert_eq!(desk.google.play.mappings(APP)[0].version_code, 7);
    let listing = desk.google.play.listing(APP, "en-US").unwrap();
    assert_eq!(listing.title.as_deref(), Some("Example"));
    assert_eq!(desk.google.play.committed_edits(APP)[0].by, ROBOT);

    // The commit ended the other account's edit, and this one is used up.
    let (status, _) = others.commit(&rival).await;
    assert_eq!(status, 400);
    let (status, _) = desk.commit(&edit).await;
    assert_eq!(status, 400);

    // A new edit starts from the committed state, version codes as strings.
    let next = desk.open_edit().await;
    let (_, track) = desk
        .edits(Method::GET, &format!("/{next}/tracks/production"), None)
        .await;
    assert_eq!(track["releases"][0]["versionCodes"], json!(["7"]));
    let (_, tracks) = desk
        .edits(Method::GET, &format!("/{next}/tracks"), None)
        .await;
    let names: Vec<&str> = tracks["tracks"]
        .as_array()
        .unwrap()
        .iter()
        .map(|track| track["track"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["alpha", "beta", "internal", "production"]);
    let (_, bundles) = desk
        .edits(Method::GET, &format!("/{next}/bundles"), None)
        .await;
    assert_eq!(bundles["bundles"][0]["versionCode"], json!(7));
}

#[tokio::test]
async fn a_caller_needs_a_live_token_the_scope_and_an_invitation_to_the_app() {
    let desk = Desk::publishing().await;
    let path = format!("/androidpublisher/v3/applications/{APP}/edits");

    let anonymous = desk.http.post(format!("{}{path}", desk.google.served.url));
    assert_eq!(anonymous.send().await.unwrap().status(), 401);

    let mut wrong_scope = Desk::reporting().await;
    wrong_scope.google.play.add_app(APP);
    wrong_scope.google.play.grant(ROBOT, APP);
    let (status, body) = wrong_scope.send(Method::POST, &path, None).await;
    assert_eq!(status, 403);
    assert_eq!(
        body["error"]["details"][0]["reason"],
        "ACCESS_TOKEN_SCOPE_INSUFFICIENT"
    );
    wrong_scope.token = token(&wrong_scope.google, ROBOT, PUBLISHER_SCOPE).await;
    assert_eq!(wrong_scope.send(Method::POST, &path, None).await.0, 200);

    let unknown = "/androidpublisher/v3/applications/com.example.unknown/edits";
    let (status, body) = desk.send(Method::POST, unknown, None).await;
    assert_eq!(status, 404, "{body}");

    desk.google.play.grant_view_only(ROBOT, APP);
    assert_eq!(desk.send(Method::POST, &path, None).await.0, 403);
    desk.google.play.revoke(ROBOT, APP);
    let (status, body) = desk.send(Method::POST, &path, None).await;
    assert_eq!(status, 403);
    assert_eq!(body["error"]["status"], "PERMISSION_DENIED");
    assert_eq!(message(&body), "The caller does not have permission");

    desk.google.play.grant(ROBOT, APP);
    let edit = desk.open_edit().await;
    desk.google.accounts.expire_tokens();
    assert_eq!(desk.commit(&edit).await.0, 401);
}

#[tokio::test]
async fn an_edit_ends_when_it_expires_is_deleted_or_its_owner_opens_another() {
    let desk = Desk::publishing().await;

    let expired = desk.open_edit().await;
    desk.google
        .served
        .shared
        .clock
        .advance(Duration::from_secs(play::EDIT_LIFE_SECS as u64 + 1));
    // The access token is as old as the edit.
    let desk = Desk {
        token: token(&desk.google, ROBOT, PUBLISHER_SCOPE).await,
        ..desk
    };
    let (status, body) = desk.commit(&expired).await;
    assert_eq!(status, 400, "{body}");

    let first = desk.open_edit().await;
    let second = desk.open_edit().await;
    assert_eq!(
        desk.google.play.open_edits(APP),
        std::slice::from_ref(&second)
    );
    assert_eq!(
        desk.edits(Method::GET, &format!("/{first}"), None).await.0,
        400
    );

    assert_eq!(
        desk.edits(Method::DELETE, &format!("/{second}"), None)
            .await
            .0,
        204
    );
    assert_eq!(desk.commit(&second).await.0, 400);
    assert_eq!(desk.commit("no-such-edit").await.0, 404);
    assert!(desk.google.play.committed_edits(APP).is_empty());

    // A release in Play Console ends an open edit too.
    let open = desk.open_edit().await;
    desk.google
        .play
        .console_release(APP, "beta", Release::new(Status::Completed, &[3]));
    assert_eq!(desk.commit(&open).await.0, 400);
}

#[tokio::test]
async fn a_release_must_follow_the_rules_of_its_fields() {
    let desk = Desk::publishing().await;
    let edit = desk.open_edit().await;
    desk.upload(&edit, "/bundles", tiny_bundle(APP, 5)).await;
    let refused = [
        json!({ "versionCodes": ["5"], "status": "completed", "userFraction": 0.5 }),
        json!({ "versionCodes": ["5"], "status": "draft", "userFraction": 0.5 }),
        json!({ "versionCodes": ["5"], "status": "inProgress", "userFraction": 1.0 }),
        json!({ "versionCodes": ["5"], "status": "inProgress", "userFraction": 0 }),
        json!({ "versionCodes": ["5"], "status": "inProgress" }),
        json!({ "versionCodes": ["5"], "status": "rolledOut" }),
        json!({ "versionCodes": ["5"] }),
        json!({ "versionCodes": ["five"], "status": "completed" }),
        json!({ "versionCodes": ["6"], "status": "completed" }),
        json!({ "versionCodes": ["5"], "status": "completed", "inAppUpdatePriority": 6 }),
        json!({ "versionCodes": ["5"], "status": "completed", "versionCode": 5 }),
        json!({ "versionCodes": ["5"], "status": "completed",
            "releaseNotes": [{ "language": "en-US", "text": "x".repeat(501) }] }),
        json!({ "versionCodes": ["5"], "status": "completed",
            "countryTargeting": { "countries": ["DE"] } }),
    ];
    for release in refused {
        let body = json!({ "releases": [release] });
        let (status, answer) = desk
            .edits(
                Method::PUT,
                &format!("/{edit}/tracks/production"),
                Some(body.clone()),
            )
            .await;
        assert_eq!(status, 400, "{body} was taken: {answer}");
        assert_eq!(answer["error"]["code"], 400);
    }
    let taken = [
        json!({ "versionCodes": ["5"], "status": "halted", "userFraction": 0.5 }),
        json!({ "versionCodes": ["5"], "status": "halted" }),
        json!({ "versionCodes": ["5"], "status": "completed", "inAppUpdatePriority": 5,
            "releaseNotes": [{ "language": "en-US", "text": "x".repeat(500) }] }),
    ];
    for release in taken {
        desk.put_track(&edit, "production", release).await;
    }
    // `qa` is the guide's name for the internal testing track, and a form
    // factor's track carries its prefix.
    let (status, track) = desk
        .edits(Method::GET, &format!("/{edit}/tracks/qa"), None)
        .await;
    assert_eq!(
        (status, &track["track"]),
        (StatusCode::OK, &json!("internal"))
    );
    let (status, _) = desk
        .edits(
            Method::GET,
            &format!("/{edit}/tracks/wear:production"),
            None,
        )
        .await;
    assert_eq!(status, 404);
    desk.google.play.add_track(APP, "wear:production");
    let edit = desk.open_edit().await;
    let (status, _) = desk
        .edits(
            Method::GET,
            &format!("/{edit}/tracks/wear:production"),
            None,
        )
        .await;
    assert_eq!(status, 200);
}

#[tokio::test]
async fn a_draft_app_takes_only_draft_releases() {
    let desk = Desk::publishing().await;
    desk.google.play.set_draft_app(APP, true);
    let edit = desk.open_edit().await;
    desk.stage(
        &edit,
        "internal",
        1,
        json!({ "versionCodes": ["1"], "status": "completed" }),
    )
    .await;
    for verb in ["validate", "commit"] {
        let (status, body) = desk
            .edits(Method::POST, &format!("/{edit}:{verb}"), None)
            .await;
        assert_eq!(status, 400);
        assert_eq!(
            message(&body),
            "Only releases with status draft may be created on draft app."
        );
    }
    desk.put_track(
        &edit,
        "internal",
        json!({ "versionCodes": ["1"], "status": "draft" }),
    )
    .await;
    assert_eq!(desk.commit(&edit).await.0, 200);
    assert_eq!(
        desk.google.play.track(APP, "internal")[0].status,
        Status::Draft
    );
}

#[tokio::test]
async fn a_commit_says_whether_review_can_start_by_itself() {
    let desk = Desk::publishing().await;
    let completed = json!({ "versionCodes": ["1"], "status": "completed" });

    let edit = desk.open_edit().await;
    desk.stage(&edit, "internal", 1, completed.clone()).await;
    let unneeded = format!("/{edit}:commit?changesNotSentForReview=true");
    let (status, body) = desk.edits(Method::POST, &unneeded, None).await;
    assert_eq!(status, 400);
    assert!(message(&body).contains("changesNotSentForReview must not be set"));

    desk.google.play.require_manual_review(APP, true);
    let (status, body) = desk.commit(&edit).await;
    assert_eq!(status, 400);
    assert!(message(&body).contains("set the query parameter changesNotSentForReview to true"));
    // A refused commit leaves the edit open.
    assert_eq!(desk.edits(Method::POST, &unneeded, None).await.0, 200);
    assert!(!desk.google.play.committed_edits(APP)[0].sent_for_review);

    desk.google.play.require_manual_review(APP, false);
    desk.google.play.set_changes_in_review(APP, true);
    let edit = desk.open_edit().await;
    desk.put_track(&edit, "beta", completed).await;
    let careful = format!("/{edit}:commit?changesInReviewBehavior=ERROR_IF_IN_REVIEW");
    let (status, body) = desk.edits(Method::POST, &careful, None).await;
    assert_eq!(status, 400);
    assert_eq!(
        body["error"]["details"][0]["reason"],
        "CHANGES_ALREADY_IN_REVIEW"
    );
    assert_eq!(desk.commit(&edit).await.0, 200);
}

#[tokio::test]
async fn a_staged_rollout_sits_beside_the_completed_release_until_it_completes() {
    let desk = Desk::publishing().await;
    desk.google
        .play
        .console_release(APP, "production", Release::new(Status::Completed, &[1]));
    let edit = desk.open_edit().await;
    let staged = json!({ "versionCodes": ["2"], "status": "inProgress", "userFraction": 0.05 });
    desk.stage(&edit, "production", 2, staged).await;
    assert_eq!(desk.commit(&edit).await.0, 200);
    let statuses = |desk: &Desk| -> Vec<(Vec<i64>, Status)> {
        desk.google
            .play
            .track(APP, "production")
            .into_iter()
            .map(|release| (release.version_codes, release.status))
            .collect()
    };
    assert_eq!(
        statuses(&desk),
        [(vec![2], Status::InProgress), (vec![1], Status::Completed)]
    );

    let halted = json!({ "versionCodes": ["2"], "status": "halted" });
    assert_eq!(desk.change_track("production", halted.clone()).await.0, 200);
    assert_eq!(
        statuses(&desk),
        [(vec![2], Status::Halted), (vec![1], Status::Completed)]
    );
    let completed = json!({ "versionCodes": ["2"], "status": "completed" });
    assert_eq!(desk.change_track("production", completed).await.0, 200);
    assert_eq!(statuses(&desk), [(vec![2], Status::Completed)]);

    // A halted completed release falls back to the one before it, which
    // cannot be halted in turn.
    assert_eq!(desk.change_track("production", halted).await.0, 200);
    assert_eq!(
        statuses(&desk),
        [(vec![2], Status::Halted), (vec![1], Status::Completed)]
    );
    let fallback = json!({ "versionCodes": ["1"], "status": "halted" });
    assert_eq!(desk.change_track("production", fallback).await.0, 400);

    // With no completed release before it, a completed release cannot halt.
    desk.google
        .play
        .console_release(APP, "beta", Release::new(Status::Completed, &[2]));
    let only = json!({ "versionCodes": ["2"], "status": "halted" });
    assert_eq!(desk.change_track("beta", only).await.0, 400);
}

#[tokio::test]
async fn an_upload_must_be_a_new_bundle_of_this_app() {
    let desk = Desk::publishing().await;
    desk.google
        .play
        .console_release(APP, "internal", Release::new(Status::Completed, &[4]));
    let edit = desk.open_edit().await;
    assert_eq!(
        desk.upload(&edit, "/bundles", b"not a zip".to_vec())
            .await
            .0,
        400
    );
    let foreign = tiny_bundle("com.example.other", 5);
    assert_eq!(desk.upload(&edit, "/bundles", foreign).await.0, 400);
    let (status, body) = desk.upload(&edit, "/bundles", tiny_bundle(APP, 4)).await;
    assert_eq!(status, 403);
    assert_eq!(message(&body), "Version code 4 has already been used.");
    let no_bundle = "/apks/9/deobfuscationFiles/proguard";
    assert_eq!(
        desk.upload(&edit, no_bundle, b"a -> b:".to_vec()).await.0,
        404
    );

    // A bundle uploaded to an edit that is never committed is lost.
    assert_eq!(
        desk.upload(&edit, "/bundles", tiny_bundle(APP, 5)).await.0,
        200
    );
    let edit = desk.open_edit().await;
    assert_eq!(
        desk.upload(&edit, "/bundles", tiny_bundle(APP, 5)).await.0,
        200
    );
}

#[tokio::test]
async fn an_exhausted_quota_refuses_in_googles_shape() {
    let desk = Desk::publishing().await;
    desk.google.play.exhaust_quota(1);
    let (status, body) = desk.edits(Method::POST, "", None).await;
    assert_eq!(status, 429);
    assert_eq!(body["error"]["status"], "RESOURCE_EXHAUSTED");
    assert_eq!(body["error"]["details"][0]["reason"], "RATE_LIMIT_EXCEEDED");
    assert_eq!(desk.edits(Method::POST, "", None).await.0, 200);
}

#[tokio::test]
async fn a_metric_set_answers_daily_rows_up_to_its_freshness() {
    let desk = Desk::reporting().await;
    let vitals = &desk.google.reporting;
    for (day, code, rate) in [
        ("2026-12-20", 7, 0.011),
        ("2026-12-21", 7, 0.012),
        ("2026-12-21", 8, 0.02),
    ] {
        vitals.set_crash_rate(APP, code, day, rate);
    }
    vitals.set_metric(
        APP,
        MetricSet::CrashRate,
        "2026-12-21",
        None,
        "distinctUsers",
        "1200",
    );

    let path = format!("/v1beta1/apps/{APP}/crashRateMetricSet");
    let (status, set) = desk.send(Method::GET, &path, None).await;
    assert_eq!(status, 200);
    let daily = set["freshnessInfo"]["freshnesses"]
        .as_array()
        .unwrap()
        .iter()
        .find(|freshness| freshness["aggregationPeriod"] == "DAILY")
        .unwrap();
    // The latest end time is the day after the latest day with data.
    assert_eq!(daily["latestEndTime"], pacific(2026, 12, 22));

    let request = |end: Value, page_token: Option<&str>| {
        let mut body = json!({
            "timelineSpec": {
                "aggregationPeriod": "DAILY",
                "startTime": pacific(2026, 12, 15),
                "endTime": end,
            },
            "dimensions": ["versionCode"],
            "metrics": ["userPerceivedCrashRate"],
            "pageSize": 2,
        });
        if let Some(token) = page_token {
            body["pageToken"] = json!(token);
        }
        body
    };
    let (status, first) = desk
        .reporting_query("crashRateMetricSet", request(pacific(2026, 12, 22), None))
        .await;
    assert_eq!(status, 200, "{first}");
    assert_eq!(
        first["rows"][0],
        json!({
            "aggregationPeriod": "DAILY",
            "startTime": pacific(2026, 12, 20),
            // versionCode is an int64 dimension: its value is `int64Value`,
            // a string in JSON.
            "dimensions": [{ "dimension": "versionCode", "int64Value": "7" }],
            "metrics": [{ "metric": "userPerceivedCrashRate", "decimalValue": { "value": "0.011" } }],
        })
    );
    let token = first["nextPageToken"].as_str().unwrap();
    let (_, second) = desk
        .reporting_query(
            "crashRateMetricSet",
            request(pacific(2026, 12, 22), Some(token)),
        )
        .await;
    assert_eq!(second["rows"].as_array().unwrap().len(), 1);
    assert_eq!(second["rows"][0]["dimensions"][0]["int64Value"], "8");
    assert!(second.get("nextPageToken").is_none());

    // Without dimensions the app-wide rows answer.
    let mut app_wide = request(pacific(2026, 12, 22), None);
    app_wide["dimensions"] = json!([]);
    app_wide["metrics"] = json!(["userPerceivedCrashRate", "distinctUsers"]);
    let (_, rows) = desk.reporting_query("crashRateMetricSet", app_wide).await;
    assert_eq!(
        rows["rows"][0]["metrics"],
        json!([{ "metric": "distinctUsers", "decimalValue": { "value": "1200" } }])
    );

    let past_freshness = request(pacific(2026, 12, 23), None);
    assert_eq!(
        desk.reporting_query("crashRateMetricSet", past_freshness)
            .await
            .0,
        400
    );
    let mut utc = request(pacific(2026, 12, 22), None);
    utc["timelineSpec"]["startTime"]["timeZone"]["id"] = json!("UTC");
    utc["timelineSpec"]["endTime"]["timeZone"]["id"] = json!("UTC");
    assert_eq!(desk.reporting_query("crashRateMetricSet", utc).await.0, 400);
    let mut wrong_metric = request(pacific(2026, 12, 22), None);
    wrong_metric["metrics"] = json!(["userPerceivedAnrRate"]);
    assert_eq!(
        desk.reporting_query("crashRateMetricSet", wrong_metric.clone())
            .await
            .0,
        400
    );
    // The ANR set knows that metric, and has no data.
    let (status, empty) = desk.reporting_query("anrRateMetricSet", wrong_metric).await;
    assert_eq!((status, empty), (StatusCode::OK, json!({})));
}

#[tokio::test]
async fn error_issues_are_searched_by_filter_interval_and_order() {
    let desk = Desk::reporting().await;
    let now = desk.google.served.shared.clock.now_utc();
    let hours_ago = |hours: i64| now - chrono::Duration::hours(hours);
    let vitals = &desk.google.reporting;
    vitals.add_issue(
        APP,
        Issue {
            reports: 50,
            users: 10,
            ..Issue::crash("crash-many-reports", hours_ago(2))
        },
    );
    vitals.add_issue(
        APP,
        Issue {
            reports: 20,
            users: 15,
            version_codes: vec![7, 9],
            ..Issue::crash("crash-many-users", hours_ago(3))
        },
    );
    vitals.add_issue(
        APP,
        Issue {
            kind: IssueKind::Anr,
            users: 5,
            ..Issue::crash("anr", hours_ago(4))
        },
    );
    vitals.add_issue(
        APP,
        Issue {
            user_perceived: false,
            users: 99,
            ..Issue::crash("background", hours_ago(5))
        },
    );
    vitals.add_issue(
        APP,
        Issue {
            users: 77,
            ..Issue::crash("last-week", hours_ago(24 * 7))
        },
    );

    let search = |query: Vec<(&'static str, String)>| {
        let request = desk
            .http
            .get(format!(
                "{}/v1beta1/apps/{APP}/errorIssues:search",
                desk.google.served.url
            ))
            .bearer_auth(&desk.token)
            .query(&query);
        async move {
            let response = request.send().await.unwrap();
            let status = response.status();
            (status, response.json::<Value>().await.unwrap())
        }
    };
    let ids = |body: &Value| -> Vec<String> {
        body["errorIssues"]
            .as_array()
            .map(|issues| {
                issues
                    .iter()
                    .map(|issue| {
                        issue["name"]
                            .as_str()
                            .unwrap()
                            .rsplit('/')
                            .next()
                            .unwrap()
                            .to_string()
                    })
                    .collect()
            })
            .unwrap_or_default()
    };
    let filter = "(errorIssueType = CRASH OR errorIssueType = ANR) AND isUserPerceived";
    // Without an interval the search covers the last 24 hours.
    let (status, found) = search(vec![
        ("filter", filter.to_string()),
        ("orderBy", "distinctUsers desc".to_string()),
        ("pageSize", "2".to_string()),
    ])
    .await;
    assert_eq!(status, 200, "{found}");
    assert_eq!(ids(&found), ["crash-many-users", "crash-many-reports"]);
    let issue = &found["errorIssues"][0];
    // int64 fields are strings.
    assert_eq!(issue["distinctUsers"], "15");
    assert_eq!(issue["errorReportCount"], "20");
    assert_eq!(issue["firstAppVersion"], json!({ "versionCode": "7" }));
    assert_eq!(issue["lastAppVersion"], json!({ "versionCode": "9" }));
    let (_, rest) = search(vec![
        ("filter", filter.to_string()),
        ("orderBy", "distinctUsers desc".to_string()),
        ("pageSize", "2".to_string()),
        (
            "pageToken",
            found["nextPageToken"].as_str().unwrap().to_string(),
        ),
    ])
    .await;
    assert_eq!(ids(&rest), ["anr"]);
    assert_eq!(rest["errorIssues"][0]["type"], "APPLICATION_NOT_RESPONDING");

    let (_, by_version) = search(vec![("filter", "versionCode = 9".to_string())]).await;
    assert_eq!(ids(&by_version), ["crash-many-users"]);

    // An interval is hour-aligned UTC.
    use chrono::{Datelike, Timelike};
    let interval = |minutes: &str| {
        let mut query = Vec::new();
        for (name, time) in [
            ("startTime", hours_ago(24 * 8)),
            ("endTime", hours_ago(24 * 6)),
        ] {
            for (field, value) in [
                ("year", time.year().to_string()),
                ("month", time.month().to_string()),
                ("day", time.day().to_string()),
                ("hours", time.hour().to_string()),
                ("minutes", minutes.to_string()),
                ("timeZone.id", "UTC".to_string()),
            ] {
                let name: &'static str =
                    Box::leak(format!("interval.{name}.{field}").into_boxed_str());
                query.push((name, value));
            }
        }
        query
    };
    let (_, last_week) = search(interval("0")).await;
    assert_eq!(ids(&last_week), ["last-week"]);
    assert_eq!(search(interval("30")).await.0, 400);

    let mixed = "versionCode = 9 OR errorIssueType = ANR";
    assert_eq!(search(vec![("filter", mixed.to_string())]).await.0, 400);
    assert_eq!(
        search(vec![("orderBy", "cause desc".to_string())]).await.0,
        400
    );
}

#[tokio::test]
async fn vitals_need_the_reporting_scope_and_the_right_to_view_the_app() {
    let mut desk = Desk::reporting().await;
    let path = format!("/v1beta1/apps/{APP}/anrRateMetricSet");
    let (status, set) = desk.send(Method::GET, &path, None).await;
    // An app without data has no freshness to tell.
    assert_eq!(
        (status, set),
        (
            StatusCode::OK,
            json!({ "name": format!("apps/{APP}/anrRateMetricSet") })
        )
    );

    desk.google.reporting.exhaust_quota(1);
    assert_eq!(desk.send(Method::GET, &path, None).await.0, 429);
    desk.google.reporting.revoke(ROBOT, APP);
    assert_eq!(desk.send(Method::GET, &path, None).await.0, 403);
    assert_eq!(
        desk.send(
            Method::GET,
            "/v1beta1/apps/com.example.unknown/anrRateMetricSet",
            None
        )
        .await
        .0,
        404
    );

    desk.google.reporting.grant(ROBOT, APP);
    desk.token = token(&desk.google, ROBOT, PUBLISHER_SCOPE).await;
    assert_eq!(desk.send(Method::GET, &path, None).await.0, 403);
}

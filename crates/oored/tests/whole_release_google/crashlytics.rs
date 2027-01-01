//! Firebase and Crashlytics: connecting an app's Firebase project, and what
//! the Health tab and the crash pages then show, read through Oore's API.

use chrono::{DateTime, Days, NaiveTime, Utc};
use oore_fakes::Fault;
use oore_fakes::google::Google;
use oore_fakes::google::crashlytics::{Added, Device, ErrorType, Event, Issue, Os, Version};
use oore_fakes::google::firebase::Platform;
use reqwest::{Method, StatusCode};
use serde_json::{Value, json};

use crate::api::{Api, App};
use crate::common::oore_at;
use crate::fixtures::Repo;
use crate::harness::{Oore, wait_for};

/// The Firebase project of the app.
const PROJECT: &str = "shop-prod";
const PROJECT_NUMBER: &str = "4711";
const APP_ID: &str = "1:4711:android:0a1b2c";
const PACKAGE: &str = "com.shop";
/// The Google Cloud project the service account lives in, which is not the
/// app's Firebase project.
const TOOLS_PROJECT: &str = "shop-tools";
const TOOLS_NUMBER: &str = "9001";
const EMAIL: &str = "crash-reader@shop-tools.iam.gserviceaccount.com";
const KEY_SECRET: &str = "FIREBASE_KEY";
/// The new version as a crash page names it in its address.
const NEW_VERSION: &str = "2.5.0%20(145)";
const CRASHLYTICS_PATH: &str = "/v1alpha/projects/*";

/// Noon in UTC, `days` days before today.
fn noon(days: u64) -> DateTime<Utc> {
    (Utc::now().date_naive() - Days::new(days))
        .and_time(NaiveTime::from_hms_opt(12, 0, 0).expect("noon"))
        .and_utc()
}

fn old() -> Version {
    Version::new("2.4.0", "141")
}

fn new() -> Version {
    Version::new("2.5.0", "145")
}

/// The Firebase project with its Android app, and the Cloud project of the
/// service account. Nobody has a role yet.
fn google_has_the_firebase_app(google: &Google) {
    google.firebase.add_project(PROJECT_NUMBER, PROJECT);
    google.firebase.add_project(TOOLS_NUMBER, TOOLS_PROJECT);
    google
        .firebase
        .add_app(PROJECT, APP_ID, Platform::Android, PACKAGE);
}

/// A crash with three reports of two people, one in the old version; an ANR
/// on an unusual phone; a caught error; and nine more people on the new
/// version, which is released. Returns the newest report of the crash.
fn google_has_crashes(google: &Google) -> Added {
    let crashlytics = &google.crashlytics;
    for (id, kind, title, subtitle) in [
        (
            "crash1",
            ErrorType::Fatal,
            "cart.dart",
            "Null check operator",
        ),
        (
            "anr1",
            ErrorType::Anr,
            "MainActivity.java",
            "Input dispatching timed out",
        ),
        (
            "caught1",
            ErrorType::NonFatal,
            "api.dart",
            "SocketException",
        ),
    ] {
        crashlytics.add_issue(APP_ID, Issue::new(id, kind, title, subtitle));
    }
    crashlytics.add_event(APP_ID, "crash1", Event::new(noon(3), &old(), "ana"));
    crashlytics.add_event(APP_ID, "crash1", Event::new(noon(2), &new(), "ana"));
    let newest = crashlytics.add_event(APP_ID, "crash1", Event::new(noon(1), &new(), "ben"));
    let mut odd = Event::new(noon(1), &new(), "cho");
    odd.device = Device::new("nothing", "A065");
    odd.os = Os::new("Unknown", "15");
    crashlytics.add_event(APP_ID, "anr1", odd);
    crashlytics.add_event(APP_ID, "caught1", Event::new(noon(1), &new(), "ana"));
    crashlytics.add_users(APP_ID, noon(1), &new(), 9);
    crashlytics.release(APP_ID, &new());
    newest
}

/// An Oore with an app whose secret `FIREBASE_KEY` is a key of the service
/// account. Firebase is not connected yet.
async fn an_app_with_the_key(google: &Google) -> (Oore, Api, App) {
    let (oore, owner) = oore_at(google).await;
    let repo = Repo::create(oore.new_dir("repo"), &[("README.md", b"a shop\n")]);
    let app = owner.create_app("Shop", &repo.path).await;
    owner
        .create_app_secret(&app, KEY_SECRET, &google.service_account(EMAIL))
        .await;
    (oore, owner, app)
}

/// Connects the app to Firebase with the Android app's ID, as the Stores tab
/// does, and waits for the first read of Crashlytics to end. Returns the
/// Android app as `GET /firebase` then shows it.
async fn connect_firebase(owner: &Api, app: &App) -> Value {
    let connected = owner
        .put(
            &format!("/v1/projects/{}/firebase", app.id),
            json!({ "service_account_secret": KEY_SECRET, "android_app_id": APP_ID }),
        )
        .await;
    assert_eq!(connected["connection"]["account"], EMAIL, "{connected}");
    crashlytics_was_read(owner, app).await
}

/// Waits until Oore has finished reading Crashlytics for the app, well or
/// not, and returns the Android app as `GET /firebase` shows it.
async fn crashlytics_was_read(owner: &Api, app: &App) -> Value {
    wait_for("Oore to read Crashlytics", || async {
        let firebase = owner
            .get(&format!("/v1/projects/{}/firebase", app.id))
            .await;
        let android = firebase["connection"]["apps"][0].clone();
        assert_eq!(android["app_id"], APP_ID, "{firebase}");
        let status = &android["status"];
        (status["reading"] == false && status.get("checked_at").is_some()).then_some(android)
    })
    .await
}

/// Presses "Refresh" on the Health tab and waits for the read of
/// Crashlytics that follows to end. An app that is due shows as being read
/// from the moment the refresh is taken, so the wait cannot end early.
async fn refresh(owner: &Api, app: &App) -> Value {
    owner
        .post("/v1/store-vitals/refresh", json!({ "project_id": app.id }))
        .await;
    crashlytics_was_read(owner, app).await
}

/// The Google Play part of the Health tab's `GET /version-use`.
async fn health(owner: &Api, app: &App) -> Value {
    let used = owner
        .get(&format!("/v1/projects/{}/version-use", app.id))
        .await;
    assert_eq!(used["connected"], true, "{used}");
    let stores = used["stores"].as_array().expect("stores");
    assert_eq!(stores.len(), 1, "{used}");
    assert_eq!(stores[0]["store"], "google_play", "{used}");
    stores[0].clone()
}

fn crashes_path(app: &App, rest: &str) -> String {
    format!("/v1/projects/{}/crashes{rest}", app.id)
}

/// The ids of listed crashes, in order.
fn ids(listed: &Value) -> Vec<&str> {
    listed
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|crash| crash["id"].as_str())
        .collect()
}

/// The calls to Crashlytics the stand-in has answered.
fn crashlytics_calls(google: &Google) -> usize {
    google.served.shared.requests.count("GET", CRASHLYTICS_PATH)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_accounts_firebase_apps_are_offered_and_connecting_one_fills_the_health_tab() {
    let google = Google::start().await;
    google_has_the_firebase_app(&google);
    google.firebase.grant_viewer(EMAIL, PROJECT);
    google.firebase.name_app(APP_ID, "Shop");
    google_has_crashes(&google);
    let (_oore, owner, app) = an_app_with_the_key(&google).await;

    // The Stores tab offers the apps the key can see, so nobody types an ID.
    let offered = offered_apps(&owner, &app).await;
    assert_eq!(
        offered,
        json!({ "apps": [{
            "platform": "android",
            "app_id": APP_ID,
            "identifier": PACKAGE,
            "name": "Shop",
            "firebase_project": PROJECT,
        }]})
    );

    let android = connect_firebase(&owner, &app).await;

    assert!(android["status"].get("problem").is_none(), "{android}");
    assert!(android.get("read_at").is_some(), "{android}");
    let health = health(&owner, &app).await;
    // 12 people used 2.5.0 this week and 3 of them had a crash or an ANR.
    let crashes = &health["crashes"];
    assert_eq!(crashes["crash_free_users"], 0.75, "{health}");
    let versions = health["versions"].as_array().expect("versions");
    assert_eq!(versions.len(), 1, "only the released version: {health}");
    assert_eq!(versions[0]["version_name"], "2.5.0");
    assert_eq!(versions[0]["build"], "145");
    assert_eq!(versions[0]["crash_free"], 0.75);
    assert_eq!(versions[0]["devices"], 12);
    // The ANR first showed in this version; the crash came with the old one.
    assert_eq!(ids(&versions[0]["new_issues"]), ["anr1"], "{health}");
    // Top crashes by people, and the errors the app caught apart from them.
    assert_eq!(ids(&crashes["issues"]), ["crash1", "anr1"], "{health}");
    let top = &crashes["issues"][0];
    assert_eq!(top["kind"], "crash");
    assert_eq!(top["title"], "cart.dart");
    assert_eq!(top["subtitle"], "Null check operator");
    assert_eq!((&top["devices"], &top["events"]), (&json!(2), &json!(3)));
    assert_eq!(top["first_version"], "2.4.0");
    assert_eq!(top["last_version"], "2.5.0");
    assert_eq!(crashes["issues"][1]["kind"], "anr");
    assert_eq!(ids(&crashes["non_fatals"]), ["caught1"], "{health}");
    assert_eq!(crashes["non_fatals"][0]["kind"], "non_fatal");
    // Home lists the Firebase app among what it watches, without a problem.
    let watched = owner.get("/v1/store-vitals").await;
    assert_eq!(watched["firebase"][0]["app_id"], APP_ID, "{watched}");
    assert!(
        watched["firebase"][0]["status"].get("problem").is_none(),
        "{watched}"
    );
}

/// What the Stores tab offers for the stored key: `GET /firebase/apps`.
async fn offered_apps(owner: &Api, app: &App) -> Value {
    let credentials = owner
        .get(&format!("/v1/projects/{}/credentials", app.id))
        .await;
    let credential = &credentials["credentials"][0];
    assert_eq!(
        credential["kind"], "google_service_account",
        "{credentials}"
    );
    assert_eq!(credential["detail"], EMAIL, "{credentials}");
    owner
        .get(&format!(
            "/v1/projects/{}/firebase/apps?credential_id={}",
            app.id,
            credential["id"].as_str().expect("a credential id")
        ))
        .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn every_firebase_app_is_offered_when_a_project_has_more_than_a_page_of_them() {
    let google = Google::start().await;
    google_has_the_firebase_app(&google);
    google.firebase.grant_viewer(EMAIL, PROJECT);
    // Google sends at most 100 apps a page.
    for index in 0..120 {
        google.firebase.add_app(
            PROJECT,
            &format!("1:{PROJECT_NUMBER}:android:{index:06x}"),
            Platform::Android,
            &format!("com.shop.flavor{index}"),
        );
    }
    let (_oore, owner, app) = an_app_with_the_key(&google).await;

    let offered = offered_apps(&owner, &app).await;

    let apps = offered["apps"].as_array().expect("apps");
    assert_eq!(apps.len(), 121, "the app and its 120 flavors");
    assert!(
        apps.iter()
            .any(|app| app["identifier"] == "com.shop.flavor119"),
        "an app of the second page is offered"
    );
    assert!(offered.get("problem").is_none(), "{offered}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn no_apps_are_offered_without_a_role_or_with_the_firebase_api_off_and_each_says_why() {
    let google = Google::start().await;
    google_has_the_firebase_app(&google);
    let (_oore, owner, app) = an_app_with_the_key(&google).await;

    // Without a role in any Firebase project the account sees none.
    let offered = offered_apps(&owner, &app).await;
    assert_eq!(offered["apps"], json!([]), "{offered}");

    // With the Firebase Management API off in the account's Cloud project,
    // Google refuses the question itself.
    google.firebase.grant_viewer(EMAIL, PROJECT);
    google.firebase.enable_api(TOOLS_PROJECT, false);
    let offered = offered_apps(&owner, &app).await;
    assert_eq!(offered["apps"], json!([]), "{offered}");
    let problem = &offered["problem"];
    assert_eq!(problem["code"], "api_off", "{offered}");
    assert_eq!(problem["account"], EMAIL, "{offered}");
    let detail = problem["detail"].as_str().unwrap_or_default();
    assert!(
        detail.contains("Firebase Management API has not been used")
            && detail.contains(&format!("project {TOOLS_NUMBER}")),
        "{offered}"
    );

    google.firebase.enable_api(TOOLS_PROJECT, true);
    let offered = offered_apps(&owner, &app).await;
    assert_eq!(offered["apps"][0]["app_id"], APP_ID, "{offered}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_crash_page_lists_the_crashes_of_a_version_and_every_report_loads_by_the_id_listed() {
    let google = Google::start().await;
    google_has_the_firebase_app(&google);
    google.firebase.grant_viewer(EMAIL, PROJECT);
    let newest = google_has_crashes(&google);
    let (_oore, owner, app) = an_app_with_the_key(&google).await;
    connect_firebase(&owner, &app).await;

    // The crashes of 2.5.0 (145), and its caught errors under their own filter.
    let listed = owner
        .get(&crashes_path(
            &app,
            &format!("?store=google_play&version={NEW_VERSION}"),
        ))
        .await;
    assert_eq!(ids(&listed["crashes"]), ["crash1", "anr1"], "{listed}");
    // In this version the crash has two reports; the third is the old version's.
    assert_eq!(listed["crashes"][0]["events"], 2, "{listed}");
    let caught = owner
        .get(&crashes_path(
            &app,
            &format!("?store=google_play&version={NEW_VERSION}&non_fatal=true"),
        ))
        .await;
    assert_eq!(ids(&caught["crashes"]), ["caught1"], "{caught}");

    // One crash, with where it happens and its reports.
    let crash = owner
        .get(&crashes_path(
            &app,
            &format!("/crash1?store=google_play&version={NEW_VERSION}"),
        ))
        .await;
    assert_eq!(crash["issue"]["id"], "crash1", "{crash}");
    assert_eq!(crash["issue"]["title"], "cart.dart");
    assert_eq!(crash["state"], "open");
    assert_eq!(
        crash["versions"],
        json!([
            { "name": "2.5.0 (145)", "devices": 2, "events": 2 },
            { "name": "2.4.0 (141)", "devices": 1, "events": 1 },
        ])
    );
    assert_eq!(
        crash["devices"],
        json!([{ "name": "Google Pixel 8", "devices": 2, "events": 2 }])
    );
    let reports = crash["events"].as_array().expect("reports");
    assert_eq!(reports.len(), 2, "{crash}");
    assert_eq!(
        reports[0]["id"],
        newest.id.as_str(),
        "newest first: {crash}"
    );
    assert_eq!(reports[0]["version"], "2.5.0 (145)");
    assert_eq!(reports[0]["device"], "Google Pixel 8");

    // Each report opens by the id the page listed. Google finds a report by
    // the end of its full name (session and event), not by its event id.
    google.served.shared.requests.clear();
    for report in reports {
        let id = report["id"].as_str().expect("a report id");
        let opened = owner
            .get(&crashes_path(
                &app,
                &format!("/crash1/events/{id}?store=google_play"),
            ))
            .await;
        assert_eq!(opened["event"]["id"], id, "{opened}");
        assert_eq!(opened["event"]["at"], report["at"], "{opened}");
    }
    let asked = google
        .served
        .shared
        .requests
        .matching("GET", "/v1alpha/projects/*/events:batchGet");
    assert_eq!(asked.len(), 2, "{asked:?}");
    assert!(
        asked[0]
            .query
            .contains(&newest.name.replace('/', "%2F").replace(':', "%3A")),
        "Oore asked by the report's full name: {}",
        asked[0].query
    );
    // The event id alone names no report.
    let (status, missing) = owner
        .send(
            Method::GET,
            &crashes_path(
                &app,
                &format!("/crash1/events/{}?store=google_play", newest.event_id),
            ),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{missing}");
    assert_eq!(missing["code"], "crash_not_found", "{missing}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_account_without_the_crashlytics_viewer_role_is_told_which_role_and_where() {
    let google = Google::start().await;
    google_has_the_firebase_app(&google);
    google_has_crashes(&google);
    let (_oore, owner, app) = an_app_with_the_key(&google).await;

    // Without a role the account sees no apps, so the ID is typed in.
    let android = connect_firebase(&owner, &app).await;

    let problem = &android["status"]["problem"];
    assert_eq!(problem["code"], "no_access", "{android}");
    assert_eq!(
        problem["message"],
        "This account needs the Firebase Crashlytics Viewer role in this Firebase project"
    );
    assert_eq!(problem["account"], EMAIL, "{android}");
    // The role is given in the app's Firebase project.
    assert_eq!(
        problem["fix_url"],
        format!("https://console.cloud.google.com/iam-admin/iam?project={PROJECT_NUMBER}")
    );
    assert!(android.get("read_at").is_none(), "{android}");
    // The Health tab has nothing to show, and a crash page says why.
    let health_before = health(&owner, &app).await;
    assert!(health_before.get("crashes").is_none(), "{health_before}");
    let (status, refused) = owner
        .send(
            Method::GET,
            &crashes_path(&app, &format!("?store=google_play&version={NEW_VERSION}")),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::BAD_GATEWAY, "{refused}");
    assert_eq!(refused["code"], "crashlytics_unavailable", "{refused}");
    assert_eq!(
        refused["error"],
        "This account needs the Firebase Crashlytics Viewer role in this Firebase project"
    );

    // Someone gives the role and presses "Refresh".
    google.firebase.grant_viewer(EMAIL, PROJECT);
    let android = refresh(&owner, &app).await;

    assert!(android["status"].get("problem").is_none(), "{android}");
    assert_eq!(
        health(&owner, &app).await["crashes"]["crash_free_users"],
        0.75
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_switched_off_crashlytics_api_names_the_service_accounts_cloud_project() {
    let google = Google::start().await;
    google_has_the_firebase_app(&google);
    google.firebase.grant_viewer(EMAIL, PROJECT);
    google_has_crashes(&google);
    // The API is off where the service account lives, not in the app's project.
    google.crashlytics.enable_api(TOOLS_PROJECT, false);
    let (_oore, owner, app) = an_app_with_the_key(&google).await;

    let android = connect_firebase(&owner, &app).await;

    let problem = &android["status"]["problem"];
    assert_eq!(problem["code"], "api_off", "{android}");
    assert_eq!(
        problem["message"],
        "The Crashlytics API is off in this account's Google Cloud project"
    );
    assert_eq!(
        problem["fix_url"],
        format!(
            "https://console.cloud.google.com/apis/library/firebasecrashlytics.googleapis.com?project={TOOLS_NUMBER}"
        ),
        "the link opens the service account's project, not the app's"
    );
    let detail = problem["detail"].as_str().unwrap_or_default();
    assert!(
        detail.contains(&format!("Google Cloud project {TOOLS_NUMBER}")),
        "{android}"
    );
    assert!(!detail.contains(PROJECT_NUMBER), "{android}");

    google.crashlytics.enable_api(TOOLS_PROJECT, true);
    let android = refresh(&owner, &app).await;
    assert!(android["status"].get("problem").is_none(), "{android}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pages_of_crashes_share_one_sign_in() {
    let google = Google::start().await;
    google_has_the_firebase_app(&google);
    google.firebase.grant_viewer(EMAIL, PROJECT);
    google_has_crashes(&google);
    let (_oore, owner, app) = an_app_with_the_key(&google).await;
    connect_firebase(&owner, &app).await;
    let page = crashes_path(&app, &format!("?store=google_play&version={NEW_VERSION}"));
    assert_eq!(ids(&owner.get(&page).await["crashes"]), ["crash1", "anr1"]);

    // The list again, then a crash: Google is not asked for another token.
    let issued = google.accounts.tokens_issued();
    let asked = crashlytics_calls(&google);
    assert_eq!(ids(&owner.get(&page).await["crashes"]), ["crash1", "anr1"]);
    let crash = owner
        .get(&crashes_path(&app, "/crash1?store=google_play"))
        .await;
    assert_eq!(crash["issue"]["title"], "cart.dart", "{crash}");
    assert!(crashlytics_calls(&google) > asked);
    assert_eq!(google.accounts.tokens_issued(), issued);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn expired_tokens_and_a_quota_refusal_between_two_pages_do_not_stay_in_the_way() {
    let google = Google::start().await;
    google_has_the_firebase_app(&google);
    google.firebase.grant_viewer(EMAIL, PROJECT);
    google_has_crashes(&google);
    let (_oore, owner, app) = an_app_with_the_key(&google).await;
    connect_firebase(&owner, &app).await;
    let page = crashes_path(&app, &format!("?store=google_play&version={NEW_VERSION}"));
    assert_eq!(ids(&owner.get(&page).await["crashes"]), ["crash1", "anr1"]);

    // Every token Google issued runs out: the next page signs in again.
    google.accounts.expire_tokens();
    let issued = google.accounts.tokens_issued();
    assert_eq!(ids(&owner.get(&page).await["crashes"]), ["crash1", "anr1"]);
    assert!(google.accounts.tokens_issued() > issued);

    // Google is out of quota for one call: the page says Crashlytics did
    // not answer, and the same page loads when it is opened again.
    google.served.shared.faults.plant(
        Fault::on("GET", CRASHLYTICS_PATH)
            .reply(
                429,
                r#"{"error":{"code":429,"message":"Quota exceeded for quota metric 'Read requests'","status":"RESOURCE_EXHAUSTED"}}"#,
            )
            .once(),
    );
    let (status, refused) = owner.send(Method::GET, &page, None).await;
    assert_eq!(status, StatusCode::BAD_GATEWAY, "{refused}");
    assert_eq!(refused["code"], "crashlytics_unavailable", "{refused}");
    assert_eq!(
        refused["error"],
        "Crashlytics did not answer. Oore tries again soon"
    );
    assert_eq!(ids(&owner.get(&page).await["crashes"]), ["crash1", "anr1"]);

    // The same during the Health tab's read: the last numbers stay, with
    // the reason they are old, until the next read.
    google.served.shared.faults.plant(
        Fault::on("GET", CRASHLYTICS_PATH).reply(
            429,
            r#"{"error":{"code":429,"message":"Quota exceeded for quota metric 'Read requests'","status":"RESOURCE_EXHAUSTED"}}"#,
        ),
    );
    let android = refresh(&owner, &app).await;
    assert_eq!(
        android["status"]["problem"]["code"], "unavailable",
        "{android}"
    );
    assert_eq!(
        health(&owner, &app).await["crashes"]["crash_free_users"],
        0.75,
        "the numbers of the last good read are still shown"
    );
    google.served.shared.faults.clear();
    let android = refresh(&owner, &app).await;
    assert!(android["status"].get("problem").is_none(), "{android}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_sign_in_crashlytics_turns_down_is_not_answered_with_give_it_a_role() {
    let google = Google::start().await;
    google_has_the_firebase_app(&google);
    google.firebase.grant_viewer(EMAIL, PROJECT);
    google_has_crashes(&google);
    let (_oore, owner, app) = an_app_with_the_key(&google).await;
    // Google issues a token and then does not accept it, as for a key that
    // was deleted a moment ago.
    google.served.shared.faults.plant(Fault::on("GET", CRASHLYTICS_PATH).reply(
        401,
        r#"{"error":{"code":401,"message":"Request had invalid authentication credentials. Expected OAuth 2 access token, login cookie or other valid authentication credential.","status":"UNAUTHENTICATED"}}"#,
    ));

    let android = connect_firebase(&owner, &app).await;

    let problem = &android["status"]["problem"];
    assert_ne!(
        problem["code"], "no_access",
        "the account has the role; a role is not what is wrong: {android}"
    );
    let shown = format!("{} {}", problem["message"], problem["detail"]);
    assert!(!shown.contains("Viewer role"), "{android}");
    assert!(
        shown.contains("did not accept the service account's sign-in (401)"),
        "{android}"
    );
    assert!(
        problem.get("fix_url").is_none(),
        "no link to the roles page: {android}"
    );
    assert!(crashlytics_calls(&google) >= 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_key_deleted_at_google_shows_as_a_key_problem_on_the_health_tab_and_the_crash_pages() {
    let google = Google::start().await;
    google_has_the_firebase_app(&google);
    google.firebase.grant_viewer(EMAIL, PROJECT);
    google_has_crashes(&google);
    let (_oore, owner, app) = an_app_with_the_key(&google).await;
    connect_firebase(&owner, &app).await;
    let asked = crashlytics_calls(&google);

    google.accounts.delete_key(EMAIL);
    let android = refresh(&owner, &app).await;

    let problem = &android["status"]["problem"];
    assert_eq!(problem["code"], "key_invalid", "{android}");
    assert_eq!(
        problem["message"],
        "Google did not accept this account's key"
    );
    assert_eq!(problem["account"], EMAIL);
    let (status, refused) = owner
        .send(
            Method::GET,
            &crashes_path(&app, "/crash1?store=google_play"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::BAD_GATEWAY, "{refused}");
    assert_eq!(refused["error"], "Google did not accept this account's key");
    assert_eq!(
        crashlytics_calls(&google),
        asked,
        "without a token Oore asks Crashlytics nothing"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_new_token_that_is_also_turned_down_is_not_kept() {
    let google = Google::start().await;
    google_has_the_firebase_app(&google);
    google.firebase.grant_viewer(EMAIL, PROJECT);
    google_has_crashes(&google);
    let (_oore, owner, app) = an_app_with_the_key(&google).await;
    connect_firebase(&owner, &app).await;
    let page = crashes_path(&app, &format!("?store=google_play&version={NEW_VERSION}"));
    owner.get(&page).await;
    google
        .served
        .shared
        .faults
        .plant(Fault::on("GET", CRASHLYTICS_PATH).reply(
            401,
            r#"{"error":{"code":401,"message":"bad token","status":"UNAUTHENTICATED"}}"#,
        ));
    // The kept token and the new one are both turned down.
    owner.send(Method::GET, &page, None).await;
    let asked = crashlytics_calls(&google);
    owner.send(Method::GET, &page, None).await;
    assert_eq!(
        crashlytics_calls(&google) - asked,
        1,
        "the refused token was kept"
    );
}

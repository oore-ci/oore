//! Android vitals: the crash and ANR rates and the top issues Google Play
//! reports for an app, read through Oore's health API as Home shows them.

use chrono::Duration;
use oore_fakes::Fault;
use oore_fakes::google::Google;
use oore_fakes::google::play::Status;
use oore_fakes::google::reporting::{Issue, IssueKind, MetricSet};
use serde_json::{Value, json};

use crate::api::Api;
use crate::common::{
    GoogleApi, PACKAGE, SERVICE_ACCOUNT, Setup, VERSION_CODE, google_knows_the_app, nothing,
    oore_with_a_pipeline_and_no_runner, oore_with_a_release_pipeline,
};

const REPORTING_PATH: &str = "/v1beta1/apps/*";

/// A day `back` days before today, as Play's reporting names days.
fn day(google: &Google, back: i64) -> String {
    let now = google.served.shared.clock.now_utc();
    (now - Duration::days(back)).format("%Y-%m-%d").to_string()
}

/// Two days of app-wide rates, one version's rates, and three issues: a
/// crash, an ANR, and a non-fatal error that is no vital.
fn google_has_vitals(google: &Google) {
    let reporting = &google.reporting;
    for (back, crash, users) in [(3, "0.02", "900"), (2, "0.03", "1000")] {
        reporting.set_row(
            PACKAGE,
            MetricSet::CrashRate,
            &day(google, back),
            &[],
            &[
                ("userPerceivedCrashRate", crash),
                ("userPerceivedCrashRate28dUserWeighted", "0.025"),
                ("distinctUsers", users),
            ],
        );
        reporting.set_row(
            PACKAGE,
            MetricSet::AnrRate,
            &day(google, back),
            &[],
            &[
                ("userPerceivedAnrRate", "0.001"),
                ("userPerceivedAnrRate28dUserWeighted", "0.002"),
                ("distinctUsers", users),
            ],
        );
    }
    let version = VERSION_CODE.to_string();
    reporting.set_row(
        PACKAGE,
        MetricSet::CrashRate,
        &day(google, 2),
        &[("versionCode", &version)],
        &[
            ("userPerceivedCrashRate7dUserWeighted", "0.04"),
            ("distinctUsers", "300"),
        ],
    );
    reporting.set_row(
        PACKAGE,
        MetricSet::AnrRate,
        &day(google, 2),
        &[("versionCode", &version)],
        &[
            ("userPerceivedAnrRate7dUserWeighted", "0.003"),
            ("distinctUsers", "300"),
        ],
    );
    let now = google.served.shared.clock.now_utc();
    reporting.add_issue(
        PACKAGE,
        Issue {
            reports: 40,
            users: 25,
            version_codes: vec![41, VERSION_CODE],
            ..Issue::crash("crash-1", now - Duration::hours(5))
        },
    );
    reporting.add_issue(
        PACKAGE,
        Issue {
            kind: IssueKind::Anr,
            cause: "Input dispatching timed out".into(),
            location: "com.example.Checkout.pay".into(),
            reports: 9,
            users: 7,
            version_codes: vec![VERSION_CODE],
            ..Issue::crash("anr-1", now - Duration::hours(30))
        },
    );
    reporting.add_issue(
        PACKAGE,
        Issue {
            kind: IssueKind::NonFatal,
            users: 500,
            ..Issue::crash("non-fatal-1", now - Duration::hours(5))
        },
    );
}

/// Presses "Refresh" for the app and returns the answer.
async fn refresh(setup: &Setup) -> Value {
    setup
        .owner
        .post(
            "/v1/store-vitals/refresh",
            json!({ "project_id": setup.app.id }),
        )
        .await
}

/// The app's entry in a store vitals answer.
fn play_app(vitals: &Value) -> &Value {
    let apps = vitals["apps"].as_array().expect("apps");
    assert_eq!(apps.len(), 1, "{vitals}");
    assert_eq!(apps[0]["store"], "google_play");
    assert_eq!(apps[0]["app_identifier"], PACKAGE);
    &apps[0]
}

fn vital<'a>(app: &'a Value, kind: &str) -> &'a Value {
    app["vitals"]
        .as_array()
        .and_then(|vitals| vitals.iter().find(|vital| vital["kind"] == kind))
        .unwrap_or_else(|| panic!("no {kind} in {app}"))
}

/// The calls to Play's reporting the stand-in has answered.
fn reporting_calls(google: &Google) -> usize {
    let requests = &google.served.shared.requests;
    requests.count("GET", REPORTING_PATH) + requests.count("POST", REPORTING_PATH)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn crash_and_anr_rates_and_the_top_issues_show_as_google_play_reports_them() {
    let google = Google::start().await;
    google_knows_the_app(&google);
    google_has_vitals(&google);
    let setup = oore_with_a_pipeline_and_no_runner(&google, "track: production").await;

    let vitals = refresh(&setup).await;

    assert_eq!(
        vitals["refresh"],
        json!({ "total": 1, "read": 1, "failed": 0, "waiting": 0 })
    );
    let app = play_app(&vitals);
    assert!(app.get("error").is_none(), "{app}");
    assert!(app["status"].get("problem").is_none(), "{app}");
    // The figure is Play Console's: the 28-day rate of the latest day.
    let crash = vital(app, "crash_rate");
    assert_eq!(crash["value"], 0.025, "{crash}");
    assert_eq!(crash["unit"], "ratio");
    assert_eq!(crash["threshold"], 0.0109, "Play's bad-behavior threshold");
    assert_eq!(crash["measured_through"], day(&google, 2));
    assert_eq!(
        crash["points"],
        json!([
            { "label": day(&google, 3), "value": 0.02, "users": 900 },
            { "label": day(&google, 2), "value": 0.03, "users": 1000 },
        ])
    );
    let anr = vital(app, "anr_rate");
    assert_eq!(anr["value"], 0.002, "{anr}");
    assert_eq!(anr["threshold"], 0.0047);
    assert_eq!(
        app["versions"],
        json!([{
            "version_code": VERSION_CODE,
            "crash_rate": 0.04,
            "anr_rate": 0.003,
            "users": 300,
            "share": 0.3,
        }])
    );
    // The crash and the ANR, most users first; the non-fatal error is no vital.
    let issues = app["issues"].as_array().expect("issues");
    let seen: Vec<_> = issues
        .iter()
        .map(|issue| {
            (
                issue["kind"].as_str().unwrap_or_default(),
                issue["users"].as_i64().unwrap_or_default(),
                issue["reports"].as_i64().unwrap_or_default(),
            )
        })
        .collect();
    assert_eq!(seen, [("crash", 25, 40), ("anr", 7, 9)], "{issues:?}");
    assert_eq!(issues[0]["cause"], "java.lang.IllegalStateException");
    assert_eq!(issues[0]["location"], "com.example.MainActivity.onCreate");
    assert_eq!(issues[0]["first_version"]["version_code"], 41);
    assert_eq!(issues[0]["last_version"]["version_code"], VERSION_CODE);
    assert_eq!(issues[1]["location"], "com.example.Checkout.pay");
    // Home reads the same without asking Google again.
    let asked = reporting_calls(&google);
    let loaded = setup.owner.get("/v1/store-vitals").await;
    assert_eq!(play_app(&loaded)["vitals"], app["vitals"]);
    assert_eq!(reporting_calls(&google), asked);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_account_that_may_not_view_vitals_is_named_and_reads_once_it_is_allowed() {
    let google = Google::start().await;
    google.play.add_app(PACKAGE);
    google.play.grant(SERVICE_ACCOUNT, PACKAGE);
    // The app has vitals, and the account may not view them.
    google_has_vitals(&google);
    let setup = oore_with_a_pipeline_and_no_runner(&google, "track: production").await;

    let refused = refresh(&setup).await;

    assert_eq!(refused["refresh"]["failed"], 1, "{refused}");
    let app = play_app(&refused);
    let problem = &app["status"]["problem"];
    assert_eq!(problem["code"], "no_access", "{app}");
    assert_eq!(problem["account"], SERVICE_ACCOUNT, "{app}");
    assert!(
        app["error"].as_str().unwrap_or_default().contains("403"),
        "{app}"
    );
    assert_eq!(app["vitals"], json!([]), "{app}");
    // The app's Stores tab shows the same problem on the connection.
    let stores = setup.owner.stores(&setup.app).await;
    assert_eq!(
        stores["google_play"]["status"]["problem"]["code"], "no_access",
        "{stores}"
    );

    // Someone gives the account the permission; meanwhile its token ran out.
    google.reporting.grant(SERVICE_ACCOUNT, PACKAGE);
    google.accounts.expire_tokens();
    let issued = google.accounts.tokens_issued();
    let read = refresh(&setup).await;

    assert_eq!(read["refresh"]["failed"], 0, "{read}");
    let app = play_app(&read);
    assert!(app["status"].get("problem").is_none(), "{app}");
    assert!(app.get("error").is_none(), "{app}");
    assert_eq!(vital(app, "crash_rate")["value"], 0.025);
    assert_eq!(app["issues"].as_array().map(Vec::len), Some(2));
    assert_eq!(
        google.accounts.tokens_issued(),
        issued + 1,
        "Oore asked for one new token when Google turned the old one down"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_quota_refusal_in_the_middle_of_a_read_is_waited_out() {
    let google = Google::start().await;
    google_knows_the_app(&google);
    google_has_vitals(&google);
    let setup = oore_with_a_pipeline_and_no_runner(&google, "track: production").await;
    google.reporting.exhaust_quota(1);

    let vitals = refresh(&setup).await;

    assert_eq!(vitals["refresh"]["failed"], 0, "{vitals}");
    let app = play_app(&vitals);
    assert_eq!(vital(app, "crash_rate")["value"], 0.025);
    assert_eq!(vital(app, "anr_rate")["value"], 0.002);
    assert_eq!(app["issues"].as_array().map(Vec::len), Some(2));
    let refused = google
        .served
        .shared
        .requests
        .all()
        .iter()
        .filter(|asked| asked.status == 429)
        .count();
    assert_eq!(refused, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_quota_refusal_that_asks_for_a_long_wait_is_shown_and_google_is_left_alone() {
    let google = Google::start().await;
    google_knows_the_app(&google);
    google_has_vitals(&google);
    let setup = oore_with_a_pipeline_and_no_runner(&google, "track: production").await;
    // Google refuses the reads and asks for two minutes.
    google.served.shared.faults.plant(
        Fault::on("*", REPORTING_PATH)
            .reply(
                429,
                r#"{"error":{"code":429,"message":"Quota exceeded for quota metric 'Queries'","status":"RESOURCE_EXHAUSTED"}}"#,
            )
            .header("Retry-After", "120"),
    );

    let refused = refresh(&setup).await;

    assert_eq!(refused["refresh"]["failed"], 1, "{refused}");
    let app = play_app(&refused);
    let problem = &app["status"]["problem"];
    assert_eq!(problem["code"], "unavailable", "{app}");
    // Google's own words, or that Oore waits: a second read of the app may
    // have come after the refused one.
    let error = app["error"].as_str().unwrap_or_default();
    assert!(
        error.contains("429") || error.contains("asked Oore to slow down; try again in"),
        "{app}"
    );
    let asked = reporting_calls(&google);
    assert!(asked >= 1, "Oore did ask");

    // Google's quota is back, and the two minutes are not over: pressing
    // "Refresh" again does not ask Google.
    google.served.shared.faults.clear();
    let again = refresh(&setup).await;

    assert_eq!(
        reporting_calls(&google),
        asked,
        "Oore waits as long as Google asked"
    );
    let app = play_app(&again);
    assert_eq!(app["status"]["problem"]["code"], "unavailable", "{app}");
}

/// The body of the query the rollout monitor sends for one version's crash rate.
fn asked_for_the_versions_crash_rate(google: &Google) -> bool {
    google
        .served
        .shared
        .requests
        .matching("POST", "/v1beta1/apps/*/crashRateMetricSet:query")
        .iter()
        .any(|asked| {
            asked.status == 200
                && asked.json()["metrics"] == json!(["userPerceivedCrashRate"])
                && asked.json()["dimensions"] == json!(["versionCode"])
        })
}

/// A release at 10% of production whose schedule allows a 2% crash rate.
async fn a_rollout_with_a_crash_limit(google: &Google) -> (Setup, String) {
    let setup = oore_with_a_release_pipeline(google, "track: production, rollout: 0.1").await;
    let (_build, release) = setup.release().await;
    let id = release["id"].as_str().expect("a release id").to_string();
    let policy = json!({
        "steps": [0.1, 0.5, 1.0],
        "interval_hours": 24.0,
        "crash_rate_threshold": 0.02,
    });
    // The schedule's limit is set by taking the schedule off and on again.
    setup.owner.act_ok(&id, "detach_schedule", nothing()).await;
    let scheduled = setup
        .owner
        .act_ok(&id, "attach_schedule", json!({ "policy": policy }))
        .await;
    assert_eq!(scheduled["policy"]["crash_rate_threshold"], 0.02);
    (setup, id)
}

fn production(google: &Google) -> (Status, Option<f64>) {
    let track = google.play.track(PACKAGE, "production");
    assert_eq!(track.len(), 1, "{track:?}");
    (track[0].status, track[0].user_fraction)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_rollout_whose_crash_rate_is_over_its_limit_is_halted() {
    let google = Google::start().await;
    google_knows_the_app(&google);
    // 5% of the sessions of this version crash; the rollout allows 2%.
    google
        .reporting
        .set_crash_rate(PACKAGE, VERSION_CODE, &day(&google, 2), 0.05);
    let (setup, id) = a_rollout_with_a_crash_limit(&google).await;
    let owner: &Api = &setup.owner;

    // "Check the store again now": the rollout monitor's check, made at once.
    let halted = owner.act_ok(&id, "retry", nothing()).await;

    assert!(asked_for_the_versions_crash_rate(&google));
    assert_eq!(halted["state"], "halted", "{halted}");
    assert_eq!(halted["rollout_fraction"], 0.1);
    assert_eq!(halted["crash_rate"], 0.05);
    assert_eq!(production(&google), (Status::Halted, Some(0.1)));
    let history = owner.history(&id).await;
    assert_eq!(
        history
            .last()
            .map(|(state, reason)| (state.as_str(), reason.as_str())),
        Some(("halted", "crash rate 5.00% reached the 2.00% threshold"))
    );
    // Checking a halted rollout again changes nothing at Google.
    let commits = google.play.committed_edits(PACKAGE).len();
    let again = owner.act_ok(&id, "retry", nothing()).await;
    assert_eq!(again["state"], "halted");
    assert_eq!(google.play.committed_edits(PACKAGE).len(), commits);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_check_now_of_a_healthy_rollout_reads_the_crash_rate_once_and_changes_nothing() {
    let google = Google::start().await;
    google_knows_the_app(&google);
    // 1% of the sessions of this version crash; the rollout allows 2%.
    google
        .reporting
        .set_crash_rate(PACKAGE, VERSION_CODE, &day(&google, 2), 0.01);
    let (setup, id) = a_rollout_with_a_crash_limit(&google).await;
    let commits = google.play.committed_edits(PACKAGE).len();
    google.served.shared.requests.clear();

    let checked = setup.owner.act_ok(&id, "retry", nothing()).await;

    assert_eq!(checked["state"], "rolling", "{checked}");
    assert_eq!(checked["rollout_fraction"], 0.1);
    assert_eq!(checked["crash_rate"], 0.01);
    assert_eq!(production(&google), (Status::InProgress, Some(0.1)));
    assert_eq!(google.play.committed_edits(PACKAGE).len(), commits);
    // One wake is one pass: one read of the track and one of the crash rate.
    let requests = &google.served.shared.requests;
    assert_eq!(
        requests.count(
            "GET",
            "/androidpublisher/v3/applications/*/edits/*/tracks/*"
        ),
        1
    );
    assert_eq!(
        requests.count("POST", "/v1beta1/apps/*/crashRateMetricSet:query"),
        1
    );
    assert!(google.play.open_edits(PACKAGE).is_empty());
}

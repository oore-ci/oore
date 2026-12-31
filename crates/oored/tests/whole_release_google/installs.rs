//! The devices that have each version installed, from the monthly reports in
//! the bucket of the Play Console developer account.

use chrono::{Datelike, Days, NaiveDate, Utc};
use oore_fakes::google::Google;
use reqwest::{Method, StatusCode};
use serde_json::{Value, json};

use crate::api::{Api, App};
use crate::common::{KEY_SECRET, PACKAGE, SERVICE_ACCOUNT, google_knows_the_app};
use crate::common::{Setup, oore_with_a_pipeline_and_no_runner};

const BUCKET: &str = "pubsite_prod_rev_0123456789";
const HEADER: &str = "Date,Package Name,App Version Code,Daily Device Installs,Daily Device Uninstalls,Daily Device Upgrades,Total User Installs,Daily User Installs,Daily User Uninstalls,Active Device Installs,Install events,Update events,Uninstall events";

/// The last day of the month before this one, which every read asks for too.
fn last_month() -> NaiveDate {
    Utc::now().date_naive().with_day(1).unwrap() - Days::new(1)
}

/// A report of one month with `installed` devices for each day and version.
fn write(google: &Google, days: &[(NaiveDate, i64, i64)]) {
    let rows: String = days
        .iter()
        .map(|(day, code, devices)| {
            format!("{day},{PACKAGE},{code},5,1,2,900,4,1,{devices},6,2,1\n")
        })
        .collect();
    let month = days[0].0.format("%Y%m").to_string();
    google
        .storage
        .put_installs(BUCKET, PACKAGE, &month, &format!("{HEADER}\n{rows}"));
}

async fn connect(owner: &Api, app: &App, more: Value) -> (StatusCode, Value) {
    let mut body = json!({ "service_account_secret": KEY_SECRET, "package_name": PACKAGE });
    body.as_object_mut()
        .unwrap()
        .extend(more.as_object().unwrap().clone());
    let path = format!("/v1/projects/{}/stores/google-play", app.id);
    owner.send(Method::PUT, &path, Some(&body)).await
}

/// The app's numbers once the read that connecting starts is over.
async fn play_app(setup: &Setup) -> Value {
    for _ in 0..200 {
        let vitals = setup.owner.get("/v1/store-vitals").await;
        let app = &vitals["apps"][0];
        if app["status"]["reading"] == false {
            return app.clone();
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    panic!("the store read never ended");
}

fn report_reads(google: &Google) -> usize {
    google
        .served
        .shared
        .requests
        .count("GET", "/storage/v1/b/*")
}

async fn an_app(google: &Google) -> Setup {
    google_knows_the_app(google);
    let setup = oore_with_a_pipeline_and_no_runner(google, "track: production").await;
    let (status, _) = connect(&setup.owner, &setup.app, json!({})).await;
    assert_eq!(status, StatusCode::OK);
    setup
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn installed_devices_show_per_version_once_the_app_names_its_reports_bucket() {
    let google = Google::start().await;
    let setup = an_app(&google).await;
    let app = play_app(&setup).await;
    assert!(app.get("installs").is_none(), "{app}");
    assert_eq!(report_reads(&google), 0, "no bucket, nothing to ask for");

    google.storage.grant(SERVICE_ACCOUNT, BUCKET);
    let end = last_month();
    write(
        &google,
        &[
            (end - Days::new(1), 41, 400),
            (end, 41, 300),
            (end, 42, 100),
        ],
    );
    let uri = format!("gs://{BUCKET}/stats/installs/");
    let (_, saved) = connect(&setup.owner, &setup.app, json!({ "reports_bucket": uri })).await;
    assert_eq!(saved["google_play"]["reports_bucket"], BUCKET, "{saved}");

    let app = play_app(&setup).await;
    assert_eq!(
        app["installs"],
        json!({
            "days": [(end - Days::new(1)).to_string(), end.to_string()],
            "devices": 400,
            "versions": [
                { "version_code": 42, "devices": 100, "shares": [null, 0.25] },
                { "version_code": 41, "devices": 300, "shares": [1.0, 0.75] },
            ],
        }),
        "{app}"
    );
    // The file of this month appears a few days in and adds its days.
    let first = end + Days::new(1);
    write(&google, &[(first, 42, 390), (first, 41, 10)]);
    // Leaving the bucket out, as an older app does, keeps it.
    let (_, saved) = connect(&setup.owner, &setup.app, json!({})).await;
    assert_eq!(saved["google_play"]["reports_bucket"], BUCKET, "{saved}");
    let app = play_app(&setup).await;
    assert_eq!(app["installs"]["days"][2], first.to_string(), "{app}");
    assert_eq!(app["installs"]["versions"][0]["devices"], 390, "{app}");

    // A file that loses its rows, or a version's count, takes nothing away.
    let month = first.format("%Y%m").to_string();
    for rows in [
        String::new(),
        format!("12/01/2026,{PACKAGE},42,5,1,2,900,4,1,9,6,2,1\n"),
        format!(
            "{first},{PACKAGE},42,5,1,2,900,4,1,99999999999999999999,6,2,1\n{first},{PACKAGE},41,5,1,2,900,4,1,5,6,2,1\n"
        ),
    ] {
        google
            .storage
            .put_installs(BUCKET, PACKAGE, &month, &format!("{HEADER}\n{rows}"));
        connect(&setup.owner, &setup.app, json!({})).await;
        let app = play_app(&setup).await;
        assert_eq!(app["installs"]["devices"], 400, "{app}");
        assert_eq!(app["installs"]["problem"]["code"], "other", "{app}");
    }

    let good = [(first, 42, 390), (first, 41, 10)];
    write(&google, &good);
    // Neither does last month's file without its rows.
    let last = end.format("%Y%m").to_string();
    google.storage.put_installs(BUCKET, PACKAGE, &last, HEADER);
    connect(&setup.owner, &setup.app, json!({})).await;
    let app = play_app(&setup).await;
    assert_eq!(
        app["installs"]["days"].as_array().unwrap().len(),
        3,
        "{app}"
    );
    assert_eq!(app["installs"]["problem"]["code"], "other", "{app}");
    // With both back, all is well again.
    write(
        &google,
        &[
            (end - Days::new(1), 41, 400),
            (end, 41, 300),
            (end, 42, 100),
        ],
    );
    connect(&setup.owner, &setup.app, json!({})).await;
    let app = play_app(&setup).await;
    assert!(app["installs"].get("problem").is_none(), "{app}");

    // Without the bucket there is nothing to show.
    connect(&setup.owner, &setup.app, json!({ "reports_bucket": "" })).await;
    let app = play_app(&setup).await;
    assert!(app.get("installs").is_none(), "{app}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refused_report_keeps_the_last_numbers_and_leaves_the_vitals_alone() {
    let google = Google::start().await;
    let setup = an_app(&google).await;
    google
        .storage
        .put_installs(BUCKET, "other.app", "202601", "");
    let bucket = json!({ "reports_bucket": BUCKET });

    connect(&setup.owner, &setup.app, bucket.clone()).await;
    let app = play_app(&setup).await;
    let problem = &app["installs"]["problem"];
    assert_eq!(problem["code"], "no_access", "{app}");
    assert_eq!(problem["account"], SERVICE_ACCOUNT, "{app}");
    assert!(app["status"].get("problem").is_none(), "{app}");
    assert_eq!(app["vitals"].as_array().map(Vec::len), Some(2), "{app}");

    google.storage.grant(SERVICE_ACCOUNT, BUCKET);
    connect(&setup.owner, &setup.app, bucket.clone()).await;
    let app = play_app(&setup).await;
    assert_eq!(app["installs"]["problem"]["code"], "app_not_found", "{app}");

    let end = last_month();
    write(&google, &[(end, 41, 300)]);
    connect(&setup.owner, &setup.app, bucket.clone()).await;
    let app = play_app(&setup).await;
    assert!(app["installs"].get("problem").is_none(), "{app}");

    google.storage.revoke(SERVICE_ACCOUNT, BUCKET);
    connect(&setup.owner, &setup.app, bucket).await;
    let app = play_app(&setup).await;
    assert_eq!(app["installs"]["problem"]["code"], "no_access", "{app}");
    assert_eq!(app["installs"]["devices"], 300, "{app}");

    // Neither does a file without a day that reads.
    google.storage.grant(SERVICE_ACCOUNT, BUCKET);
    let month = end.format("%Y%m").to_string();
    for rows in ["", "12/01/2026,x,41,1,1,1,1,1,1,9,1,1,1\n"] {
        google
            .storage
            .put_installs(BUCKET, PACKAGE, &month, &format!("{HEADER}\n{rows}"));
        connect(&setup.owner, &setup.app, json!({})).await;
        let app = play_app(&setup).await;
        assert_eq!(app["installs"]["devices"], 300, "{app}");
        assert_eq!(app["installs"]["problem"]["code"], "other", "{app}");
    }

    // The numbers of one developer account never stand in for another's.
    let other = json!({ "reports_bucket": "pubsite_prod_999" });
    connect(&setup.owner, &setup.app, other).await;
    let app = play_app(&setup).await;
    assert_eq!(app["installs"]["days"], json!([]), "{app}");
    assert_eq!(app["installs"]["problem"]["code"], "app_not_found", "{app}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_bucket_that_is_not_google_plays_is_turned_down_and_never_asked() {
    let google = Google::start().await;
    let setup = an_app(&google).await;
    for bucket in [
        "gs://private-backups/stats",
        "../b/x",
        "pubsite_prod_rev_1?a",
    ] {
        let (status, answer) = connect(
            &setup.owner,
            &setup.app,
            json!({ "reports_bucket": bucket }),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{bucket}: {answer}");
        assert_eq!(answer["code"], "invalid_reports_bucket", "{answer}");
    }
    play_app(&setup).await;
    assert_eq!(report_reads(&google), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_cli_adds_only_the_bucket_to_a_connected_app() {
    let google = Google::start().await;
    let setup = an_app(&google).await;
    let before = setup.owner.stores(&setup.app).await["google_play"].clone();
    // A second key makes "the only key" no answer.
    let other = google.service_account("other@whole-release.iam.gserviceaccount.com");
    setup
        .owner
        .create_app_secret(&setup.app, "OTHER_PLAY_ACCOUNT", &other)
        .await;

    let saved = setup
        .oore
        .oore_cli(
            "someone",
            &[
                "store",
                "connect",
                "google-play",
                "--json",
                "--app",
                &setup.app.id,
                "--url",
                &setup.oore.url,
                "--token",
                setup.owner.token().unwrap(),
                "--reports-bucket",
                &format!("gs://{BUCKET}"),
            ],
        )
        .await;
    let after = setup.owner.stores(&setup.app).await["google_play"].clone();
    assert_eq!(after["reports_bucket"], BUCKET, "{saved}");
    assert_eq!(after["credential_id"], before["credential_id"], "{after}");
    assert_eq!(after["package_name"], PACKAGE, "{after}");
    let audit = setup.owner.get("/v1/audit-logs").await;
    assert!(
        audit.to_string().contains(BUCKET),
        "the audit log names the bucket: {audit}"
    );
}
